// SPDX-License-Identifier: MPL-2.0
//! The authoritative tick driver and its input buffers.
//!
//! The server owns the tick counter. Clients stamp each input with the tick it is meant for and
//! send it ahead of time; every input packet repeats the last few inputs ([`InputBundle`]), so one
//! lost packet heals from the next (the redundant-input technique of the Overwatch GDC 2017
//! netcode talk and G. Fiedler's "Deterministic Lockstep", gafferongames.com, 2014). Each tick the
//! driver hands the simulation the inputs that arrived for that tick, in peer-id order; a peer
//! whose input is missing is counted and left out, and the game decides how to fill the gap.
//!
//! Bundles are size-aware (ADR-7896): [`InputHistory::bundles_within`] cuts the history into
//! runs that each fit one datagram, newest first, and an input larger than a datagram travels on
//! the reliable input lane (`tick u64 | input`, at most [`MAX_RELIABLE_INPUT_BYTES`]).
//!
//! With a late merge set ([`TickDriver::set_late_merge`], spec 120 § 6.3), an input that arrives
//! after its tick was simulated without it is not dropped: it is merged into the next tick the
//! driver builds, so a button press is never lost (a duplicate of it merges nothing).
//!
//! Time enters through [`TickClock`] as elapsed milliseconds, so tests step it exactly.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::payload::NetCodec;
use crate::session::PeerId;
use crate::wire::{WireError, WireReader, WireWriter};

/// Inputs gathered for one tick, by peer id. Peers whose input never arrived are absent.
pub type TickInputs<I> = BTreeMap<PeerId, I>;

/// Most inputs one bundle may carry.
pub const MAX_BUNDLE_INPUTS: usize = 32;

/// Tick history kept for [`TickDriver::inputs_at`].
pub const TICK_HISTORY: usize = 64;

/// How far back a late input may be merged (spec 120 § 6.3): about 4 s at 60 Hz, a one-second
/// stall on a 300 ms path with room to spare. Older late inputs are dropped.
pub const LATE_MERGE_TICKS: u64 = 256;

/// One peer's pending inputs, sorted by tick.
#[derive(Debug, Clone)]
pub struct InputBuffer<I> {
    pending: VecDeque<(u64, I)>,
    capacity: usize,
    consumed_through: Option<u64>,
}

impl<I> InputBuffer<I> {
    /// A buffer holding at most `capacity` future ticks.
    pub fn new(capacity: usize) -> Self {
        Self {
            pending: VecDeque::with_capacity(capacity),
            capacity: capacity.max(1),
            consumed_through: None,
        }
    }

    /// Buffers `input` for `tick`. Duplicates, ticks already simulated and ticks older than a full
    /// buffer are ignored; returns whether it was stored.
    pub fn insert(&mut self, tick: u64, input: I) -> bool {
        if self.consumed_through.is_some_and(|c| tick <= c) {
            return false;
        }
        match self.pending.binary_search_by_key(&tick, |(t, _)| *t) {
            Ok(_) => false,
            Err(mut pos) => {
                if self.pending.len() >= self.capacity {
                    if pos == 0 {
                        return false;
                    }
                    self.pending.pop_front();
                    pos -= 1;
                }
                self.pending.insert(pos, (tick, input));
                true
            }
        }
    }

    /// Takes the input for `tick` and discards anything older; `None` if it never arrived.
    pub fn take(&mut self, tick: u64) -> Option<I> {
        self.consumed_through = Some(self.consumed_through.map_or(tick, |c| c.max(tick)));
        while self.pending.front().is_some_and(|(t, _)| *t < tick) {
            self.pending.pop_front();
        }
        if self.pending.front().is_some_and(|(t, _)| *t == tick) {
            return self.pending.pop_front().map(|(_, i)| i);
        }
        None
    }

    /// True when an input for `tick` is waiting.
    pub fn has(&self, tick: u64) -> bool {
        self.pending.binary_search_by_key(&tick, |(t, _)| *t).is_ok()
    }

    /// Oldest buffered tick.
    pub fn first_tick(&self) -> Option<u64> {
        self.pending.front().map(|(t, _)| *t)
    }

    /// Inputs waiting.
    pub fn len(&self) -> usize {
        self.pending.len()
    }

    /// True when nothing waits.
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }
}

/// Fixed-step accumulator: turns elapsed milliseconds into whole ticks.
#[derive(Debug, Clone)]
pub struct TickClock {
    tick_rate_hz: u32,
    accumulated_us: u64,
    max_catch_up: u32,
}

impl TickClock {
    /// A clock at `tick_rate_hz` (clamped to 1..=1000) that runs at most `max_catch_up` ticks per
    /// call (the rest of a long stall is dropped rather than spiraling).
    pub fn new(tick_rate_hz: u32, max_catch_up: u32) -> Self {
        Self {
            tick_rate_hz: tick_rate_hz.clamp(1, 1000),
            accumulated_us: 0,
            max_catch_up: max_catch_up.max(1),
        }
    }

    /// Tick rate.
    pub fn tick_rate_hz(&self) -> u32 {
        self.tick_rate_hz
    }

    /// Length of one tick in microseconds.
    pub fn tick_us(&self) -> u64 {
        1_000_000 / u64::from(self.tick_rate_hz)
    }

    /// Adds `elapsed_ms` and returns how many ticks are due now.
    pub fn advance(&mut self, elapsed_ms: u64) -> u32 {
        self.accumulated_us = self
            .accumulated_us
            .saturating_add(elapsed_ms.saturating_mul(1000));
        let step = self.tick_us();
        let due = self.accumulated_us / step;
        let run = due.min(u64::from(self.max_catch_up));
        self.accumulated_us = if due > run {
            0
        } else {
            self.accumulated_us - run * step
        };
        run as u32
    }
}

/// Server-side driver: buffers per-peer input and advances the authoritative tick.
#[derive(Debug, Clone)]
pub struct TickDriver<I> {
    tick: u64,
    buffer_capacity: usize,
    buffers: BTreeMap<PeerId, InputBuffer<I>>,
    missed: BTreeMap<PeerId, u64>,
    history: VecDeque<(u64, TickInputs<I>)>,
    /// Spec 120 § 6.3: `merge(late, next)` for inputs that missed their tick (`None` = drop them).
    late_merge: Option<fn(I, I) -> I>,
    /// Recent ticks each peer missed (the last [`LATE_MERGE_TICKS`]): a late input for one of them
    /// is merged once.
    missed_ticks: BTreeMap<PeerId, BTreeSet<u64>>,
    /// Late inputs waiting for the next tick, merged in tick order.
    late: BTreeMap<PeerId, I>,
    /// Late inputs merged (`late_merged`).
    late_merged: BTreeMap<PeerId, u64>,
}

impl<I: Clone> TickDriver<I> {
    /// A driver at tick 0 whose per-peer buffers hold `buffer_capacity` ticks.
    pub fn new(buffer_capacity: usize) -> Self {
        Self {
            tick: 0,
            buffer_capacity: buffer_capacity.max(1),
            buffers: BTreeMap::new(),
            missed: BTreeMap::new(),
            history: VecDeque::with_capacity(TICK_HISTORY),
            late_merge: None,
            missed_ticks: BTreeMap::new(),
            late: BTreeMap::new(),
            late_merged: BTreeMap::new(),
        }
    }

    /// Spec 120 § 6.3: merges an input that arrives after its tick was simulated without it into
    /// the next tick the driver builds, as `merge(late, next)` when that tick has its own input
    /// (keep the presses, take the newest analog values) and as the late input itself when it does
    /// not. Only a tick the peer missed (within the last [`LATE_MERGE_TICKS`]) takes a late input,
    /// once; a duplicate or a late copy of an input already used is ignored. `None` (the default of [`TickDriver::new`]) drops late inputs.
    /// [`crate::NetServer`] sets [`NetCodec::merge_late`] of the game's input.
    pub fn set_late_merge(&mut self, merge: Option<fn(I, I) -> I>) {
        self.late_merge = merge;
        if merge.is_none() {
            self.late.clear();
        }
    }

    /// Late inputs of `peer` merged into a later tick since it joined.
    pub fn late_merged(&self, peer: PeerId) -> u64 {
        self.late_merged.get(&peer).copied().unwrap_or(0)
    }

    /// The next tick to simulate.
    pub fn tick(&self) -> u64 {
        self.tick
    }

    /// Moves an empty driver to `tick` (a lockstep host that resumes a migrated match, spec 120
    /// § 10.5), or a server that skips ticks: the next tick simulated is `tick`. Buffered inputs
    /// before it are dropped. When `tick` moves the driver, so are the late inputs waiting to merge
    /// and the record of missed ticks a late input could still fill: a tick before the move would
    /// otherwise merge into the first tick after it.
    pub(crate) fn resume_at(&mut self, tick: u64) {
        if tick != self.tick {
            self.late.clear();
            self.missed_ticks.clear();
        }
        self.tick = tick;
        if let Some(before) = tick.checked_sub(1) {
            for buffer in self.buffers.values_mut() {
                buffer.take(before);
            }
        }
    }

    /// Starts collecting input for `peer`.
    pub fn add_peer(&mut self, peer: PeerId) {
        self.buffers
            .entry(peer)
            .or_insert_with(|| InputBuffer::new(self.buffer_capacity));
        self.missed.entry(peer).or_insert(0);
    }

    /// Stops collecting input for `peer`.
    pub fn remove_peer(&mut self, peer: PeerId) {
        self.buffers.remove(&peer);
        self.missed.remove(&peer);
        self.missed_ticks.remove(&peer);
        self.late.remove(&peer);
        self.late_merged.remove(&peer);
    }

    /// Peers registered.
    pub fn peers(&self) -> impl Iterator<Item = PeerId> + '_ {
        self.buffers.keys().copied()
    }

    /// Buffers one input; returns whether it was stored. Unknown peers, past ticks and ticks
    /// further ahead than the buffer holds are ignored (an over-eager or hostile client cannot
    /// crowd out the inputs the server is about to use).
    /// With a late merge set, an input for a tick the peer missed is kept for the next tick
    /// instead (and returns true once).
    pub fn push_input(&mut self, peer: PeerId, tick: u64, input: I) -> bool {
        if tick < self.tick {
            return self.push_late(peer, tick, input);
        }
        if tick - self.tick >= self.buffer_capacity as u64 {
            return false;
        }
        self.buffers.get_mut(&peer).is_some_and(|b| b.insert(tick, input))
    }

    fn push_late(&mut self, peer: PeerId, tick: u64, input: I) -> bool {
        let Some(merge) = self.late_merge else {
            return false;
        };
        if !self.missed_ticks.get_mut(&peer).is_some_and(|m| m.remove(&tick)) {
            return false;
        }
        // An older late input is merged under a newer one; inputs arrive mostly in order, and a
        // newer tick's analog values win either way.
        let merged = match self.late.remove(&peer) {
            Some(prev) => merge(prev, input),
            None => input,
        };
        self.late.insert(peer, merged);
        *self.late_merged.entry(peer).or_insert(0) += 1;
        true
    }

    /// True when every registered peer has input waiting for `tick`.
    pub fn all_ready_for(&self, tick: u64) -> bool {
        !self.buffers.is_empty() && self.buffers.values().all(|b| b.has(tick))
    }

    /// True when `peer` is registered and has input waiting for `tick`. Reads only: nothing is
    /// taken or counted (ADR-7892).
    pub fn has_input(&self, peer: PeerId, tick: u64) -> bool {
        self.buffers.get(&peer).is_some_and(|b| b.has(tick))
    }

    /// True when every peer of `peers` has input waiting for `tick`: [`Self::all_ready_for`] over
    /// a set the game chooses, for example its live players while a cleanly leaving peer waits
    /// for its committed removal tick. Registered peers outside `peers` are ignored and keep their
    /// buffers; a peer of `peers` that is not registered is not ready. An empty set is not ready,
    /// as in [`Self::all_ready_for`]. Reads only (ADR-7892).
    pub fn ready_for<P: IntoIterator<Item = PeerId>>(&self, tick: u64, peers: P) -> bool {
        let mut any = false;
        for peer in peers {
            if !self.has_input(peer, tick) {
                return false;
            }
            any = true;
        }
        any
    }

    /// Advances one tick: collects the inputs for it, runs `step(tick, &inputs)`, records history
    /// and returns the inputs.
    pub fn advance<F: FnMut(u64, &TickInputs<I>)>(&mut self, mut step: F) -> TickInputs<I> {
        let current = self.tick;
        let mut inputs = TickInputs::new();
        let keep_from = current.saturating_sub(LATE_MERGE_TICKS);
        for (peer, buffer) in &mut self.buffers {
            let own = buffer.take(current);
            if own.is_none() {
                *self.missed.entry(*peer).or_insert(0) += 1;
                if self.late_merge.is_some() {
                    let m = self.missed_ticks.entry(*peer).or_default();
                    m.insert(current);
                    while m.first().is_some_and(|t| *t < keep_from) {
                        m.pop_first();
                    }
                }
            }
            let late = self.late.remove(peer);
            let input = match (late, own, self.late_merge) {
                (Some(late), Some(own), Some(merge)) => Some(merge(late, own)),
                (Some(late), None, _) => Some(late),
                (_, own, _) => own,
            };
            if let Some(input) = input {
                inputs.insert(*peer, input);
            }
        }
        if self.history.len() >= TICK_HISTORY {
            self.history.pop_front();
        }
        self.history.push_back((current, inputs.clone()));
        step(current, &inputs);
        self.tick = current + 1;
        inputs
    }

    /// Ticks `peer` missed since it joined.
    pub fn missed(&self, peer: PeerId) -> u64 {
        self.missed.get(&peer).copied().unwrap_or(0)
    }

    /// The inputs used for a recent tick (the last [`TICK_HISTORY`]).
    pub fn inputs_at(&self, tick: u64) -> Option<&TickInputs<I>> {
        self.history.iter().find(|(t, _)| *t == tick).map(|(_, i)| i)
    }
}

/// A run of consecutive inputs, newest last: `first_tick u64 | count u8 | input*`.
#[derive(Debug, Clone, PartialEq)]
pub struct InputBundle<I> {
    /// Tick of the first input.
    pub first_tick: u64,
    /// Inputs for `first_tick`, `first_tick + 1`, ...
    pub inputs: Vec<I>,
}

impl<I: NetCodec> InputBundle<I> {
    /// Encodes the bundle.
    pub fn encode(&self, w: &mut WireWriter) {
        let count = self.inputs.len().min(MAX_BUNDLE_INPUTS);
        // Only the newest `count` inputs fit: stamp the first one that is written.
        let skipped = (self.inputs.len() - count) as u64;
        w.u64(self.first_tick.saturating_add(skipped));
        w.u8(count as u8);
        // The first input in full, each next one against the one before (`NetCodec::encode_delta`,
        // a full value unless the game codes deltas; ADR-8312).
        let mut previous: Option<&I> = None;
        for input in &self.inputs[self.inputs.len() - count..] {
            match previous {
                Some(p) => input.encode_delta(p, w),
                None => input.encode(w),
            }
            previous = Some(input);
        }
    }

    /// Decodes a bundle (untrusted bytes).
    pub fn decode(r: &mut WireReader<'_>) -> Result<Self, WireError> {
        let first_tick = r.u64()?;
        let count = usize::from(r.u8()?);
        if count > MAX_BUNDLE_INPUTS {
            return Err(WireError::TooLong {
                len: count,
                max: MAX_BUNDLE_INPUTS,
            });
        }
        let mut inputs: Vec<I> = Vec::with_capacity(count);
        for _ in 0..count {
            let input = match inputs.last() {
                Some(p) => I::decode_delta(p, r)?,
                None => I::decode(r)?,
            };
            inputs.push(input);
        }
        Ok(Self { first_tick, inputs })
    }

    /// Tick of the last (newest) input; `None` for an empty bundle.
    pub fn last_tick(&self) -> Option<u64> {
        let n = self.inputs.len().checked_sub(1)?;
        Some(self.first_tick.saturating_add(n as u64))
    }

    /// `(tick, input)` pairs.
    pub fn iter(&self) -> impl Iterator<Item = (u64, &I)> {
        self.inputs
            .iter()
            .enumerate()
            .map(|(i, input)| (self.first_tick.saturating_add(i as u64), input))
    }
}

/// How far behind the newest input a remembered one may be, in ticks (the server's default input
/// buffer): older inputs can no longer matter, and a push this far behind the newest means the
/// tick numbering restarted (ADR-8312).
pub const MAX_UNACKED_INPUTS: usize = 64;

/// The residual input loss loss-aware redundancy aims at (spec 120 § 6.1 item 3): 0.1 %.
pub const RESIDUAL_INPUT_LOSS: f64 = 0.001;

/// Datagrams each input should ride in so that, at independent loss `loss`, it is lost with
/// probability at most [`RESIDUAL_INPUT_LOSS`]: `ceil(log(0.001) / log(loss))` (spec 120 § 6.1
/// item 3, ADR-8312). `loss` is clamped to `[0.001, 0.5]`, so the count is 1 to 10.
pub fn loss_aware_copies(loss: f64) -> u8 {
    let p = if loss.is_finite() {
        loss.clamp(0.001, 0.5)
    } else {
        0.5
    };
    (RESIDUAL_INPUT_LOSS.ln() / p.ln()).ceil().clamp(1.0, 10.0) as u8
}

/// One remembered input: its tick, the input and the datagrams it rode in so far.
#[derive(Debug, Clone)]
pub(crate) struct Remembered<I> {
    tick: u64,
    input: I,
    copies: u8,
}

/// Client side: remembers recent inputs and builds redundant bundles from them.
///
/// It keeps the newest unacknowledged inputs (spec 120 § 6.1 item 1, unacked-only redundancy;
/// ADR-8312): an input the server acknowledged ([`InputHistory::ack_through`]) is dropped and never
/// sent again, and at most `redundancy` inputs are kept, or the loss-aware copy count when that is
/// larger (`NetClient` sets it from the loss it measures). The `NetClient` default redundancy is
/// [`MAX_BUNDLE_INPUTS`], so every unacknowledged input rides along while one bundle holds it. A
/// tick that does not follow the newest one (a skipped tick, a repeated one, an older one) no
/// longer restarts the history: the inputs are kept sorted by tick, a repeated tick keeps its
/// first input, and bundles are cut into runs of consecutive ticks.
#[derive(Debug, Clone)]
pub struct InputHistory<I> {
    redundancy: usize,
    /// The loss-aware copy count: keeps at least this many inputs when `redundancy` is lower.
    copies_floor: usize,
    /// Sorted by tick, no duplicates.
    recent: VecDeque<Remembered<I>>,
    /// Newest tick the server acknowledged: every input up to it arrived or no longer matters.
    acked_through: Option<u64>,
    /// Ticks after `acked_through` known to have arrived (ADR-11160 (3)): their datagram was
    /// acknowledged. They are not remembered again (every copy the server may get agrees).
    delivered: BTreeSet<u64>,
    /// On an unmeasured queued link, large inputs older than the requested tick only need
    /// their loss-aware copies. The requested input can itself be a late sample.
    pub(crate) cap_large_repeats_before: Option<u64>,
}

impl<I: Clone> InputHistory<I> {
    /// A history repeating the last `redundancy` unacknowledged inputs (1..=[`MAX_BUNDLE_INPUTS`]).
    pub fn new(redundancy: usize) -> Self {
        Self {
            redundancy: redundancy.clamp(1, MAX_BUNDLE_INPUTS),
            copies_floor: 1,
            recent: VecDeque::new(),
            acked_through: None,
            delivered: BTreeSet::new(),
            cap_large_repeats_before: None,
        }
    }

    /// Sets the loss-aware copy count ([`loss_aware_copies`] of the measured loss): the history
    /// keeps at least that many inputs even when `redundancy` is lower, so each input rides in
    /// that many datagrams (spec 120 § 6.1 item 3). Takes effect from the next push.
    pub(crate) fn set_copies_floor(&mut self, copies: u8) {
        self.copies_floor = usize::from(copies).clamp(1, MAX_BUNDLE_INPUTS);
    }

    /// Inputs kept at most.
    fn capacity(&self) -> usize {
        self.redundancy.max(self.copies_floor)
    }

    /// Records the input for `tick`. A tick already remembered keeps its first input (every copy
    /// the server may receive agrees); a tick at or before the acknowledged one is dropped; a tick
    /// further than [`MAX_UNACKED_INPUTS`] before the newest starts the history over (the tick
    /// numbering restarted).
    pub fn push(&mut self, tick: u64, input: I) {
        let _ = self.push_undoable(tick, input);
    }

    /// The server acknowledged every input up to `tick` (its newest contiguous input tick, spec
    /// 120 § 6.4): those inputs are dropped and are never sent again. An older acknowledgment
    /// than one already taken changes nothing.
    pub fn ack_through(&mut self, tick: u64) {
        if self.acked_through.is_some_and(|a| a >= tick) {
            return;
        }
        self.acked_through = Some(tick);
        while self.recent.front().is_some_and(|r| r.tick <= tick) {
            self.recent.pop_front();
        }
        match tick.checked_add(1) {
            Some(next) => self.delivered = self.delivered.split_off(&next),
            None => self.delivered.clear(),
        }
    }

    /// The inputs of ticks `first..=last` arrived (ADR-11160 (3)): the datagram of a bundle that
    /// held them was acknowledged. They are dropped and never sent again, without waiting for
    /// the server's input feedback (its newest contiguous tick, sent every 250 ms); an older
    /// input that did not ride in that datagram stays. At most [`MAX_UNACKED_INPUTS`] such
    /// ticks are remembered past the acknowledged one.
    pub fn delivered(&mut self, first: u64, last: u64) {
        let first = match self.acked_through {
            Some(a) => match a.checked_add(1) {
                Some(next) => first.max(next),
                None => return,
            },
            None => first,
        };
        if first > last {
            return;
        }
        self.recent.retain(|r| r.tick < first || r.tick > last);
        let newest = self
            .newest_tick()
            .into_iter()
            .chain(self.delivered.last().copied())
            .fold(last, u64::max);
        // Clip before iterating: inclusive spans can overflow at u64::MAX and a
        // caller may report more ticks than fit in the bounded delivery window.
        let oldest = newest.saturating_sub((MAX_UNACKED_INPUTS - 1) as u64);
        self.delivered.extend(first.max(oldest)..=last);
        self.delivered = self.delivered.split_off(&oldest);
    }

    /// Forgets the inputs of `tick` and later and that any of them arrived, so those ticks take
    /// a fresh input each (the client's tick estimate stepped back past them, ADR-16146). The
    /// acknowledged tick stays: the server has every input up to it.
    pub(crate) fn forget_from(&mut self, tick: u64) {
        while self.recent.back().is_some_and(|r| r.tick >= tick) {
            self.recent.pop_back();
        }
        let _ = self.delivered.split_off(&tick);
    }

    /// The newest tick the server acknowledged, if any.
    pub fn acked_through(&self) -> Option<u64> {
        self.acked_through
    }

    /// The bundle of the newest run of consecutive inputs (at most [`MAX_BUNDLE_INPUTS`]), or
    /// `None` before the first input.
    pub fn bundle(&self) -> Option<InputBundle<I>> {
        let end = self.recent.len();
        let mut start = end.checked_sub(1)?;
        while start > 0
            && end - start < MAX_BUNDLE_INPUTS
            && self.recent[start - 1].tick.checked_add(1) == Some(self.recent[start].tick)
        {
            start -= 1;
        }
        Some(InputBundle {
            first_tick: self.recent[start].tick,
            inputs: self.recent.range(start..end).map(|r| r.input.clone()).collect(),
        })
    }

    /// Encoded bytes of every remembered input (what the full redundancy repeats), without the
    /// bundle headers (ADR-11022).
    pub fn history_bytes(&self) -> usize
    where
        I: NetCodec,
    {
        self.recent.iter().filter_map(|r| encoded_len(&r.input)).sum()
    }

    /// Encoded bytes of the newest `n` remembered inputs, without the bundle header (ADR-11049).
    pub fn newest_bytes(&self, n: usize) -> usize
    where
        I: NetCodec,
    {
        self.recent
            .iter()
            .rev()
            .take(n)
            .filter_map(|r| encoded_len(&r.input))
            .sum()
    }

    /// Encoded bytes of the newest input and of the consecutive older ones, up to `n` inputs in
    /// all, that each encode to at most `max_older` bytes; without the bundle header
    /// (ADR-11088). The floor of a trimmed send: an older input larger than the trim's share of
    /// one send is not carried again (it rode once as the newest), so a large input does not
    /// fill the trimmed uplink with copies of itself. The newest input counts whatever its size.
    pub fn newest_bytes_within(&self, n: usize, max_older: usize) -> usize
    where
        I: NetCodec,
    {
        let mut newest = self.recent.iter().rev().take(n);
        let Some(first) = newest.next().and_then(|r| encoded_len(&r.input)) else {
            return 0;
        };
        first
            + newest
                .map_while(|r| encoded_len(&r.input).filter(|len| *len <= max_older))
                .sum::<usize>()
    }

    /// Inputs remembered.
    pub fn len(&self) -> usize {
        self.recent.len()
    }

    /// True before the first input (or once every input is acknowledged).
    pub fn is_empty(&self) -> bool {
        self.recent.is_empty()
    }

    /// The newest remembered tick.
    pub fn newest_tick(&self) -> Option<u64> {
        self.recent.back().map(|r| r.tick)
    }

    /// The remembered input of `tick`.
    pub(crate) fn get(&self, tick: u64) -> Option<&I> {
        let i = self.recent.binary_search_by_key(&tick, |r| r.tick).ok()?;
        self.recent.get(i).map(|r| &r.input)
    }

    /// [`InputHistory::push`], returning what it changed so [`InputHistory::undo`] can restore
    /// the history exactly (ADR-7896: a sample whose send failed must not stay in the history).
    pub(crate) fn push_undoable(&mut self, tick: u64, input: I) -> PushUndo<I> {
        if self.acked_through.is_some_and(|a| tick <= a) || self.delivered.contains(&tick) {
            return PushUndo::Nothing;
        }
        let far_back = self
            .newest_tick()
            .is_some_and(|n| n > tick && n - tick > MAX_UNACKED_INPUTS as u64);
        if far_back {
            let old = std::mem::take(&mut self.recent);
            let acked = self.acked_through.take();
            let delivered = std::mem::take(&mut self.delivered);
            self.recent.push_back(Remembered {
                tick,
                input,
                copies: 0,
            });
            return PushUndo::Restarted(old, acked, delivered);
        }
        let pos = match self.recent.binary_search_by_key(&tick, |r| r.tick) {
            Ok(_) => return PushUndo::Nothing,
            Err(pos) => pos,
        };
        self.recent.insert(
            pos,
            Remembered {
                tick,
                input,
                copies: 0,
            },
        );
        // Over capacity, or too old to matter to the server any more: the oldest go.
        let mut evicted = Vec::new();
        while self.recent.len() > self.capacity()
            || self.recent.front().is_some_and(|r| {
                self.newest_tick()
                    .is_some_and(|n| n - r.tick >= MAX_UNACKED_INPUTS as u64)
            })
        {
            match self.recent.pop_front() {
                Some(r) => evicted.push(r),
                None => break,
            }
        }
        PushUndo::Inserted(tick, evicted)
    }

    /// Takes back the push that returned `undo` (it must be the latest change).
    pub(crate) fn undo(&mut self, undo: PushUndo<I>) {
        match undo {
            PushUndo::Nothing => {}
            PushUndo::Restarted(old, acked, delivered) => {
                self.recent = old;
                self.acked_through = acked;
                self.delivered = delivered;
            }
            PushUndo::Inserted(tick, evicted) => {
                if let Ok(i) = self.recent.binary_search_by_key(&tick, |r| r.tick) {
                    self.recent.remove(i);
                }
                for r in evicted.into_iter().rev() {
                    self.recent.push_front(r);
                }
            }
        }
    }
}

/// What one [`InputHistory`] push changed.
#[derive(Debug)]
pub(crate) enum PushUndo<I> {
    /// Nothing (a repeated or acknowledged tick).
    Nothing,
    /// The tick numbering restarted: the previous history, acknowledgment and deliveries.
    Restarted(VecDeque<Remembered<I>>, Option<u64>, BTreeSet<u64>),
    /// The tick was inserted; the oldest inputs it pushed out, oldest first.
    Inserted(u64, Vec<Remembered<I>>),
}

/// Bytes of an encoded [`InputBundle`] in front of its inputs: `first_tick u64 | count u8`.
pub const BUNDLE_HEADER_BYTES: usize = 9;

/// Largest encoded input the reliable input lane carries (ADR-7896): an input too large for one
/// datagram travels reliably, fragmented by the reliable channel, as `tick u64 | input`. A
/// protocol constant both ends agree on; a server refuses a longer one as hostile input. With
/// the default 64-tick input buffer one peer can hold at most 1 MiB of such inputs on the server.
pub const MAX_RELIABLE_INPUT_BYTES: usize = 16 * 1024;

/// Encodes `tick u64 | input` for the reliable input lane, or fails with
/// [`crate::SendError::TooLarge`] when the input encodes longer than [`MAX_RELIABLE_INPUT_BYTES`]
/// (or not at all). `lane` is written first.
pub(crate) fn encode_reliable_input<I: NetCodec>(
    lane: u8,
    tick: u64,
    input: &I,
) -> Result<Vec<u8>, crate::connection::SendError> {
    let mut body = WireWriter::new();
    input.encode(&mut body);
    let len = body.len();
    let too_large = crate::connection::SendError::TooLarge {
        len,
        max: MAX_RELIABLE_INPUT_BYTES,
    };
    let body = body.finish_checked().map_err(|_| too_large.clone())?;
    if body.len() > MAX_RELIABLE_INPUT_BYTES {
        return Err(too_large);
    }
    let mut w = WireWriter::with_capacity(1 + 8 + body.len());
    w.u8(lane);
    w.u64(tick);
    w.raw(&body);
    Ok(w.finish())
}

/// Decodes the body of a reliable input message (after the lane byte; untrusted bytes). The
/// length is checked before the input decoder runs: an input longer than
/// [`MAX_RELIABLE_INPUT_BYTES`] is [`WireError::TooLong`] (a protocol violation, ADR-7892), and
/// bytes left after the input are an error.
pub(crate) fn decode_reliable_input<I: NetCodec>(r: &mut WireReader<'_>) -> Result<(u64, I), WireError> {
    let tick = r.u64()?;
    if r.remaining() > MAX_RELIABLE_INPUT_BYTES {
        return Err(WireError::TooLong {
            len: r.remaining(),
            max: MAX_RELIABLE_INPUT_BYTES,
        });
    }
    let input = I::decode(r)?;
    r.finish()?;
    Ok((tick, input))
}

/// The encoded length of `value`, or `None` when its encoding fails.
pub(crate) fn encoded_len<I: NetCodec>(value: &I) -> Option<usize> {
    let mut w = WireWriter::new();
    value.encode(&mut w);
    w.finish_checked().ok().map(|b| b.len())
}

/// Datagrams one input send may use for its unreliable bundles (ADR-7896). The first carries the
/// newest inputs; when the remembered history does not fit one datagram, the older inputs follow
/// in up to this many minus one more, so large inputs keep their redundancy under loss.
pub const MAX_INPUT_BUNDLES_PER_SEND: usize = 4;

/// The share of what the uplink carries that one tick's input send may take while the path shows
/// a standing queue (ADR-11022): input redundancy is sized to the uplink. A 64 kbit/s uplink
/// behind a 0.5 s queue held 15 unacknowledged inputs in every bundle, and the bundles kept the
/// queue full (the acknowledgments the redundancy waits for queue behind them). A quarter
/// (ADR-11088; it was a half): with the datagram's own overhead the input class then takes
/// about a third of a 64 kbit/s uplink, which leaves a 4 KiB order the rest to arrive within a
/// second (on the 64 kbit/s-uplink thin rows the worst order round trip p95 went from 2.1 s to 1.8 s).
pub const INPUT_UPLINK_SHARE: f64 = 0.25;

/// The smoothed loss at which the client's uplink counts as overfilled and its input
/// redundancy is trimmed (ADR-11022): a drop-tail uplink offered more than it carries loses the
/// excess (three quarters of it at four times its rate), random loss of up to a fifth does not
/// trim.
pub const UPLINK_TRIM_LOSS: f64 = 0.2;

/// Inputs above this encoded size can fill a thin uplink while their first ACK is queued.
const LARGE_INPUT_BYTES: usize = 256;

/// The share of the uplink's measured capacity (packet dispersion,
/// `Connection::path_capacity_bytes_per_second`) an untrimmed input send rate may take, headers
/// included, before the uplink counts as overfilled at once (ADR-11160 (4)).
pub const UPLINK_CAPACITY_SHARE: f64 = 0.8;

/// How long an uplink trim lasts at least once it is set or renewed, milliseconds (ADR-11022).
pub const UPLINK_TRIM_HOLD_MS: u64 = 3_000;

/// The share of the ack-eliciting bytes sent over the latest second that the path must
/// acknowledge, below which the sender's own path counts as short (ADR-11049). Only
/// ack-eliciting packets count on both sides: an acknowledgment-only packet is never
/// acknowledged, so counting it read every client as short (ADR-11022's run t4). Random loss up to
/// a fifth leaves more.
pub const UPLINK_SHORTFALL: f64 = 0.8;

/// How long the shortfall must last without a gap before the uplink counts as overfilled,
/// milliseconds (ADR-11049). A drop-tail bottleneck offered more than it carries stays short for
/// as long as it is offered that much; a fade or a burst of loss does not.
pub const UPLINK_SHORTFALL_HOLD_MS: u64 = 2_000;

/// A gap, milliseconds: a feedback round that lasted longer than twice its length plus this
/// carried no acknowledgment for most of it (a fade, an outage, a blackout). It ends any
/// shortfall reading (ADR-11049): what was lost in it says nothing about the link's rate.
pub const UPLINK_GAP_SLACK_MS: u64 = 100;

/// Newest inputs a trimmed bundle still carries, whatever the trim's rate (ADR-11049): three
/// copies hold the residual input loss at 0.1 % on a 10 % random-loss link
/// ([`loss_aware_copies`] of 0.1).
pub const UPLINK_TRIM_MIN_INPUTS: usize = 3;

/// The window the shortfall reads, milliseconds (the rate controller's delivery window).
const SHORTFALL_WINDOW_MS: u64 = 1_000;

/// Reads whether this side overfills its own path (ADR-11049), from the ack-eliciting bytes sent
/// and acknowledged in each feedback round. Overfilled: over the latest second the path
/// acknowledged under [`UPLINK_SHORTFALL`] of what was sent, and that held for
/// [`UPLINK_SHORTFALL_HOLD_MS`] without a gap (a round stretched by [`UPLINK_GAP_SLACK_MS`] past
/// twice its length, or one that acknowledged nothing). The verdict is what the path carried.
#[derive(Debug, Clone, Default)]
pub(crate) struct ShortfallMeter {
    /// `(round end, round length, ack-eliciting bytes sent, ack-eliciting bytes acknowledged)`.
    window: VecDeque<(u64, u64, u64, u64)>,
    /// Since when the window has read short without a gap.
    since_ms: Option<u64>,
    /// What the path carried over the window while overfilled, bytes per second.
    overfilled: Option<f64>,
}

impl ShortfallMeter {
    /// Feeds one feedback round: it ended at `now_ms` after `interval_ms`, its nominal length was
    /// `round_ms`, and `sent` / `acked` ack-eliciting body bytes left and were newly acknowledged.
    pub(crate) fn on_round(&mut self, now_ms: u64, interval_ms: u64, round_ms: u64, sent: u64, acked: u64) {
        let gap = acked == 0 || interval_ms > round_ms.saturating_mul(2).saturating_add(UPLINK_GAP_SLACK_MS);
        if gap {
            *self = Self::default();
            return;
        }
        self.window.push_back((now_ms, interval_ms.max(1), sent, acked));
        while self.window.len() > 1
            && self
                .window
                .front()
                .is_some_and(|d| now_ms.saturating_sub(d.0) >= SHORTFALL_WINDOW_MS)
        {
            self.window.pop_front();
        }
        let (span, sent, acked) = self
            .window
            .iter()
            .fold((0u64, 0u64, 0u64), |(t, s, a), d| (t + d.1, s + d.2, a + d.3));
        let short = sent > 0 && (acked as f64) < UPLINK_SHORTFALL * sent as f64;
        if !short {
            self.since_ms = None;
            self.overfilled = None;
            return;
        }
        let since = *self.since_ms.get_or_insert(now_ms.saturating_sub(interval_ms));
        self.overfilled = (now_ms.saturating_sub(since) >= UPLINK_SHORTFALL_HOLD_MS)
            .then(|| acked as f64 * 1_000.0 / span.max(1) as f64);
    }

    /// What the path carried, bytes per second, while this side overfills it; `None` otherwise.
    pub(crate) fn overfilled(&self) -> Option<f64> {
        self.overfilled
    }
}

/// How long an untrimmed send must have fit the trim's share without a break before a trim
/// ends, milliseconds (ADR-11088). One instant's fit released the trim whenever no large input
/// happened to be remembered: on thin-64k-128k the next 0.5-1 KiB input then rode in every tick's
/// bundle until acknowledged (15-28 datagrams over 400 B a second, up to 3.4x the uplink) and the
/// shortfall reading needed 2 s to trim again. A game that sends such inputs every second or so
/// never fits this long; one whose inputs are all small fits from the first tick the queue drains.
pub const UPLINK_TRIM_RELEASE_MS: u64 = 10_000;

/// A client's uplink trim (ADR-11022, ADR-11049, ADR-11088): input redundancy is held to
/// [`INPUT_UPLINK_SHARE`] of what the uplink carried when it was found overfilled, until the full
/// redundancy has fit that for [`UPLINK_TRIM_RELEASE_MS`].
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct UplinkTrim {
    /// What the uplink carried when it was found overfilled, bytes per second (0 = no trim).
    pub carried_bytes_per_second: f64,
    /// The trim lasts at least until this.
    pub until_ms: u64,
    /// Since when an untrimmed send has fit the share without a break, while trimmed
    /// (ADR-11088).
    pub fits_since_ms: Option<u64>,
}

impl UplinkTrim {
    /// Updates the trim and returns the rate input redundancy is sized to, if any. `queue_ms` is
    /// the round trip's standing queue (`None` with the rate controller off), `loss` the
    /// controller's smoothed loss, `carried` what the path delivered over the latest second,
    /// `shortfall` what it carried while the connection's shortfall reading (ack-eliciting
    /// bytes only, held 2 s without a gap) found it overfilled, and `history_bytes_per_second`
    /// what the full redundancy would send (`NetClient` passes the bytes of every bundle one
    /// untrimmed send would carry, [`InputHistory::send_bytes`], times the tick rate).
    /// Overfilled: that shortfall, or a standing queue of `crate::cc::QUEUE_DELAY_THRESHOLD_MS`
    /// together with a loss of [`UPLINK_TRIM_LOSS`]. A trim ends, [`UPLINK_TRIM_HOLD_MS`] after it
    /// was last renewed, once the uplink is no longer overfilled and the full redundancy fits
    /// [`INPUT_UPLINK_SHARE`] of its rate, and has fit it at every update for
    /// [`UPLINK_TRIM_RELEASE_MS`] (ADR-11088); the controller off ends it.
    pub fn update(
        &mut self,
        now_ms: u64,
        queue_ms: Option<f64>,
        loss: f64,
        carried: f64,
        shortfall: Option<f64>,
        history_bytes_per_second: f64,
    ) -> Option<f64> {
        let Some(queue) = queue_ms else {
            *self = Self::default();
            return None;
        };
        // Both at once: burst loss on a link the client does not fill (Wi-Fi fades) and a queue
        // cross traffic keeps standing on the downlink are where redundancy is needed most.
        let queued =
            (carried > 0.0 && queue >= crate::cc::QUEUE_DELAY_THRESHOLD_MS && loss >= UPLINK_TRIM_LOSS)
                .then_some(carried);
        // The trim follows what the path carried: proportional to the shortfall it showed.
        let overfill = shortfall.filter(|c| *c > 0.0).or(queued);
        if let Some(carried) = overfill {
            let rate = if self.carried_bytes_per_second > 0.0 {
                self.carried_bytes_per_second.min(carried)
            } else {
                carried
            };
            *self = Self {
                carried_bytes_per_second: rate,
                until_ms: now_ms.saturating_add(UPLINK_TRIM_HOLD_MS),
                fits_since_ms: None,
            };
        } else if self.carried_bytes_per_second > 0.0 {
            // The full redundancy must fit without a break (ADR-11088): one large input in the
            // history starts the wait over.
            if history_bytes_per_second <= INPUT_UPLINK_SHARE * self.carried_bytes_per_second {
                let since = *self.fits_since_ms.get_or_insert(now_ms);
                if now_ms >= self.until_ms && now_ms.saturating_sub(since) >= UPLINK_TRIM_RELEASE_MS {
                    *self = Self::default();
                }
            } else {
                self.fits_since_ms = None;
            }
        }
        (self.carried_bytes_per_second > 0.0).then_some(self.carried_bytes_per_second)
    }
}

/// The bytes one trimmed input send may take for its bundle (ADR-11022, ADR-11088):
/// [`INPUT_UPLINK_SHARE`] of one tick of the trim's rate, before the floor of the newest inputs
/// ([`uplink_input_budget`]).
pub fn uplink_share_per_send(tick_rate_hz: u32, trim_bytes_per_second: f64) -> usize {
    (trim_bytes_per_second.max(0.0) * INPUT_UPLINK_SHARE / f64::from(tick_rate_hz.max(1))) as usize
}

/// Whether an uplink capacity reading under the send rate trims input redundancy (ADR-11160
/// (4), ADR-16164). A packet train's narrow-path rate (`narrow_path`) measures the bottleneck
/// and trims at once. A passive packet-pair reading trims only behind a standing queue of
/// [`crate::cc::QUEUE_DELAY_THRESHOLD_MS`] (`queue_ms`, `None` with the rate controller off):
/// per-packet jitter spreads a pair that met no bottleneck, so on a random-loss link the
/// reading runs under what the path carries.
pub(crate) fn capacity_reading_trims(narrow_path: bool, queue_ms: Option<f64>) -> bool {
    narrow_path || queue_ms.is_some_and(|q| q >= crate::cc::QUEUE_DELAY_THRESHOLD_MS)
}

/// The bundle budget and bundle count of one input send (ADR-11022): `datagram_bytes` and
/// [`MAX_INPUT_BUNDLES_PER_SEND`] without an uplink trim ([`UplinkTrim::update`]); with one, a
/// single bundle of [`INPUT_UPLINK_SHARE`] of one tick of the trim's rate, never under the inputs
/// it must carry (`newest_bytes`: the newest [`UPLINK_TRIM_MIN_INPUTS`], ADR-11049, so the newest
/// still goes unreliably when it fits a datagram; `NetClient` passes
/// [`InputHistory::newest_bytes_within`] the share, ADR-11088, so an older input larger than the
/// share is not repeated) nor over `datagram_bytes`.
pub fn uplink_input_budget(
    datagram_bytes: usize,
    newest_bytes: usize,
    tick_rate_hz: u32,
    trim_bytes_per_second: Option<f64>,
) -> (usize, usize) {
    let full = (datagram_bytes, MAX_INPUT_BUNDLES_PER_SEND);
    let Some(rate) = trim_bytes_per_second.filter(|r| *r > 0.0) else {
        return full;
    };
    let bytes = uplink_share_per_send(tick_rate_hz, rate)
        .max(newest_bytes.saturating_add(BUNDLE_HEADER_BYTES))
        .min(datagram_bytes);
    (bytes, 1)
}

impl<I: Clone + NetCodec> InputHistory<I> {
    /// The bundle of the newest consecutive inputs whose encoding fits `max_bytes` (header
    /// included): it always ends at the newest input, and holds as many older ones as fit
    /// (ADR-7896). `None` when even the newest input alone does not fit, or before the first
    /// input. Small inputs get the whole history, as [`InputHistory::bundle`] gives.
    pub fn bundle_within(&self, max_bytes: usize) -> Option<InputBundle<I>> {
        let newest = self.newest_tick()?;
        let bundle = self.bundles_within(max_bytes, 1).into_iter().next()?;
        (bundle.last_tick() == Some(newest)).then_some(bundle)
    }

    /// The remembered history cut into at most `max_bundles` bundles of consecutive inputs, each
    /// encoding to at most `max_bytes`, newest first (ADR-7896). When the newest input fits, the
    /// first bundle is [`InputHistory::bundle_within`]; each next one holds the inputs just older
    /// than the one before (a gap in the ticks also ends a bundle). An input too large for a
    /// bundle on its own (it travels on the reliable input lane) is skipped, so the inputs older
    /// than it keep their redundancy.
    pub fn bundles_within(&self, max_bytes: usize, max_bundles: usize) -> Vec<InputBundle<I>> {
        self.cut_bundles(max_bytes, max_bundles, u8::MAX)
            .into_iter()
            .map(|(start, end)| self.bundle_of(start, end))
            .collect()
    }

    /// Plans a send without spending any input copies (ADR-11288). Each bundle after the
    /// first holds an input with fewer than `min_copies` queued copies. The sender calls
    /// `note_queued` only for bundles the connection accepts.
    pub(crate) fn plan_bundles(
        &self,
        max_bytes: usize,
        max_bundles: usize,
        min_copies: u8,
    ) -> Vec<InputBundle<I>> {
        self.cut_bundles(max_bytes, max_bundles, min_copies)
            .into_iter()
            .map(|(start, end)| self.bundle_of(start, end))
            .collect()
    }

    /// Counts a copy of each remembered input in a bundle the connection accepted (ADR-11288).
    pub(crate) fn note_queued(&mut self, bundle: &InputBundle<I>) {
        for (tick, _) in bundle.iter() {
            if let Ok(index) = self.recent.binary_search_by_key(&tick, |r| r.tick) {
                self.recent[index].copies = self.recent[index].copies.saturating_add(1);
            }
        }
    }

    /// Undoes [`Self::note_queued`] for an unsent bundle that catch-up coalescing cancelled before
    /// transmission so cancelled bundles never spend redundancy copies.
    pub(crate) fn cancel_queued_copy(&mut self, first_tick: u64, last_tick: u64) {
        for entry in &mut self.recent {
            if entry.tick >= first_tick && entry.tick <= last_tick {
                entry.copies = entry.copies.saturating_sub(1);
            }
        }
    }

    /// Models a successful send for the history's unit tests: plan and count every bundle.
    #[cfg(test)]
    pub(crate) fn bundles_for_send(
        &mut self,
        max_bytes: usize,
        max_bundles: usize,
        min_copies: u8,
    ) -> Vec<InputBundle<I>> {
        let bundles = self.plan_bundles(max_bytes, max_bundles, min_copies);
        for bundle in &bundles {
            self.note_queued(bundle);
        }
        bundles
    }

    /// Encoded bytes (bundle headers included) of the bundles `InputHistory::plan_bundles`
    /// would return for these arguments, without counting a copy (ADR-11049): what one send
    /// carries untrimmed.
    pub fn send_bytes(&self, max_bytes: usize, max_bundles: usize, min_copies: u8) -> usize {
        self.cut_bundles(max_bytes, max_bundles, min_copies)
            .into_iter()
            .map(|(start, end)| {
                BUNDLE_HEADER_BYTES
                    + self
                        .recent
                        .range(start..end)
                        .filter_map(|r| encoded_len(&r.input))
                        .sum::<usize>()
            })
            .sum()
    }

    fn bundle_of(&self, start: usize, end: usize) -> InputBundle<I> {
        InputBundle {
            first_tick: self.recent.get(start).map_or(0, |r| r.tick),
            inputs: self.recent.range(start..end).map(|r| r.input.clone()).collect(),
        }
    }

    /// `(start, end)` index ranges of the bundles, newest first. Bundles after the first are kept
    /// only when one of their inputs has fewer than `min_copies` copies.
    fn cut_bundles(&self, max_bytes: usize, max_bundles: usize, min_copies: u8) -> Vec<(usize, usize)> {
        let mut ranges = Vec::new();
        // Index one past the newest input not yet in a bundle.
        let mut end = self.recent.len();
        while end > 0 && ranges.len() < max_bundles {
            let mut used = BUNDLE_HEADER_BYTES;
            let mut start = end;
            while start > 0 && end - start < MAX_BUNDLE_INPUTS {
                let candidate = &self.recent[start - 1];
                // A gap in the ticks ends the bundle: it carries consecutive inputs only.
                if start < end && candidate.tick.checked_add(1) != Some(self.recent[start].tick) {
                    break;
                }
                // An input whose encoding fails (a field over its length prefix) never fits.
                let Some(len) = encoded_len(&candidate.input) else {
                    break;
                };
                // A large older input that has ridden enough datagrams is a gap. Smaller
                // inputs on either side keep their redundancy and a fresh input always rides.
                let copies_filled = len > LARGE_INPUT_BYTES
                    && candidate.copies >= min_copies
                    && self
                        .cap_large_repeats_before
                        .is_some_and(|tick| candidate.tick < tick);
                if copies_filled || used.saturating_add(len) > max_bytes {
                    break;
                }
                used += len;
                start -= 1;
            }
            if start == end {
                end -= 1; // No bundle holds this input: skip it.
                continue;
            }
            let wanted = ranges.is_empty() || self.recent.range(start..end).any(|r| r.copies < min_copies);
            if wanted {
                ranges.push((start, end));
            }
            end = start;
        }
        ranges
    }
}

/// The share of the uplink's rate that the datagrams of the input sends may cost in headers
/// alone (ADR-11160 (1)): the IP and UDP headers, the endpoint header and seal, and the packet
/// header of every datagram an input send starts. At 30 Hz such a datagram costs about 71 bytes
/// before its first input, 2.1 kB/s, a quarter of a 64 kbit/s uplink.
pub const INPUT_HEADER_SHARE: f64 = 0.15;

/// The longest input send interval, ticks (ADR-11160 (1)): an input waits at most one tick for
/// the send that carries it.
pub const MAX_INPUT_SEND_INTERVAL: u32 = 2;

/// How long the uplink's rate must support a shorter input send interval, with
/// [`INPUT_CADENCE_MARGIN`] to spare, before the cadence returns to it, milliseconds
/// (ADR-11160 (1)).
pub const INPUT_CADENCE_HOLD_MS: u64 = 5_000;

/// The margin a shorter send interval needs on the uplink's rate before the cadence returns to
/// it (ADR-11160 (1)): a rate near the line does not switch the cadence every round.
pub const INPUT_CADENCE_MARGIN: f64 = 1.25;

/// The input send cadence of a thin uplink (ADR-11160 (1)). An input send costs a datagram, and
/// on a 64 kbit/s uplink the headers of one datagram per tick took about a quarter of the link
/// before any input rode in it (and the acknowledgments that left in datagrams of their own
/// between the input sends took as much again). While the uplink's measured capacity is too low
/// for one datagram per tick at [`INPUT_HEADER_SHARE`], inputs are sent every second tick: each
/// send carries the inputs of both ticks (the bundle holds every unacknowledged input anyway), so
/// the headers and the redundancy are paid once for two ticks, and the input of the odd tick
/// reaches the server one tick later (the input lead the server's feedback steers absorbs it).
///
/// The interval is the shortest `k` in `1..=`[`MAX_INPUT_SEND_INTERVAL`] whose header cost
/// `datagram_bytes * tick_rate / k` fits [`INPUT_HEADER_SHARE`] of the rate. It lengthens only
/// on a capacity reading (`NetClient` passes the packet-dispersion capacity,
/// `Connection::path_capacity_bytes_per_second`), never on the controller's target or on what
/// the path carried (a client that sends little carries little, and is cut to little after any
/// queue, whatever its link carries). It shortens once the capacity reading (if any) and the
/// target have both carried the shorter interval with [`INPUT_CADENCE_MARGIN`] for
/// [`INPUT_CADENCE_HOLD_MS`]. The controller off is interval 1. Pure: time is passed in.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct InputCadence {
    /// The current interval, ticks (0 before the first update reads as 1).
    pub interval: u32,
    /// Since when the rates have supported a shorter interval without a break.
    pub shorter_since_ms: Option<u64>,
    /// The last tick an input send left on (`None`: the next input goes at once).
    pub last_sent_tick: Option<u64>,
}

impl InputCadence {
    /// The interval `rate` needs: the shortest whose header cost, at `margin` times the cost,
    /// fits the share.
    fn needed(rate: f64, datagram_bytes: usize, tick_rate_hz: u32, margin: f64) -> u32 {
        let per_second = datagram_bytes as f64 * f64::from(tick_rate_hz.max(1));
        (1..MAX_INPUT_SEND_INTERVAL)
            .find(|&k| per_second / f64::from(k) * margin <= INPUT_HEADER_SHARE * rate)
            .unwrap_or(MAX_INPUT_SEND_INTERVAL)
    }

    /// Updates the interval and returns it. `capacity` is the uplink's measured capacity, bytes
    /// per second (`None`: no reading), `target` the controller's target (`None`: the controller
    /// is off), `datagram_bytes` what one datagram costs before its first input (every header).
    pub fn update(
        &mut self,
        now_ms: u64,
        capacity: Option<f64>,
        target: Option<f64>,
        datagram_bytes: usize,
        tick_rate_hz: u32,
    ) -> u32 {
        let current = self.interval.max(1);
        let Some(target) = target else {
            self.interval = 1;
            self.shorter_since_ms = None;
            return 1;
        };
        let capacity = capacity.filter(|c| *c > 0.0);
        let needed = capacity.map_or(1, |c| Self::needed(c, datagram_bytes, tick_rate_hz, 1.0));
        if needed >= current {
            self.interval = needed;
            self.shorter_since_ms = None;
            return needed;
        }
        let shorter = capacity
            .map_or(1, |c| {
                Self::needed(c, datagram_bytes, tick_rate_hz, INPUT_CADENCE_MARGIN)
            })
            .max(Self::needed(
                target,
                datagram_bytes,
                tick_rate_hz,
                INPUT_CADENCE_MARGIN,
            ));
        if shorter < current {
            let since = *self.shorter_since_ms.get_or_insert(now_ms);
            if now_ms.saturating_sub(since) >= INPUT_CADENCE_HOLD_MS {
                self.interval = shorter;
                self.shorter_since_ms = None;
            }
        } else {
            self.shorter_since_ms = None;
        }
        self.interval = self.interval.max(1);
        self.interval
    }

    /// True when the input of `tick` waits for the next send: under the interval since the
    /// last send. A tick at or past the interval (or the first input) leaves now, and is noted.
    pub fn holds(&mut self, tick: u64) -> bool {
        let interval = u64::from(self.interval.max(1));
        if let Some(last) = self.last_sent_tick
            && interval > 1
            && tick > last
            && tick - last < interval
        {
            return true;
        }
        self.last_sent_tick = Some(tick);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_held_input_at_the_last_tick_does_not_overflow() {
        let mut cadence = InputCadence {
            interval: 2,
            last_sent_tick: Some(u64::MAX - 1),
            ..Default::default()
        };
        assert!(cadence.holds(u64::MAX));
        assert_eq!(cadence.last_sent_tick, Some(u64::MAX - 1));
        cadence.last_sent_tick = Some(u64::MAX - 2);
        assert!(!cadence.holds(u64::MAX));
        assert_eq!(cadence.last_sent_tick, Some(u64::MAX));
    }

    /// ADR-16146: forgetting from a tick drops the inputs of that tick and later and the record
    /// that they arrived, so those ticks take a fresh input; older inputs and the acknowledged
    /// tick stay.
    #[test]
    fn forgetting_from_a_tick_lets_it_take_a_fresh_input() {
        let mut h = InputHistory::<u32>::new(MAX_BUNDLE_INPUTS);
        for tick in 10..20 {
            h.push(tick, tick as u32);
        }
        h.ack_through(11);
        h.delivered(16, 17);
        h.push(17, 0);
        assert_eq!(h.get(17), None, "an arrived tick is not remembered again");
        h.forget_from(15);
        assert_eq!(h.newest_tick(), Some(14));
        assert_eq!(h.acked_through(), Some(11));
        h.push(15, 150);
        h.push(17, 170);
        assert_eq!(h.get(15), Some(&150));
        assert_eq!(h.get(17), Some(&170), "the arrived record went with the tick");
        assert_eq!(h.get(12), Some(&12), "older inputs stay");
        h.push(11, 110);
        assert_eq!(h.get(11), None, "the acknowledged tick stays acknowledged");
    }

    /// ADR-11160 (1): a 64 kbit/s uplink sends inputs every second tick, a 256 kbit/s one and
    /// a fast one every tick; the interval lengthens at once and shortens only after the rate
    /// carried the shorter one with margin for the hold.
    #[test]
    fn a_thin_uplink_sends_its_inputs_every_second_tick() {
        let d = 71;
        let fast = Some(256_000.0);
        let mut c = InputCadence::default();
        assert_eq!(
            c.update(0, None, None, d, 30),
            1,
            "the controller off: every tick"
        );
        assert_eq!(
            c.update(0, None, fast, d, 30),
            1,
            "no capacity reading: every tick"
        );
        assert_eq!(
            c.update(0, None, Some(4_000.0), d, 30),
            1,
            "a low target alone never lengthens it"
        );
        assert_eq!(
            c.update(0, Some(32_000.0), fast, d, 30),
            1,
            "256 kbit/s: every tick"
        );
        assert_eq!(
            c.update(100, Some(7_000.0), Some(6_000.0), d, 30),
            2,
            "64 kbit/s: every second tick"
        );
        // The capacity reading gone and the target low: it stays.
        assert_eq!(c.update(200, None, Some(6_000.0), d, 30), 2);
        assert_eq!(
            c.update(20_000, None, Some(15_000.0), d, 30),
            2,
            "over the line, not with the margin"
        );
        // With the margin, only after the hold.
        assert_eq!(c.update(30_000, None, Some(20_000.0), d, 30), 2);
        assert_eq!(c.update(34_999, None, Some(20_000.0), d, 30), 2);
        assert_eq!(c.update(35_000, None, Some(20_000.0), d, 30), 1);
        // A capacity reading under the line holds it whatever the target.
        assert_eq!(c.update(36_000, Some(7_000.0), fast, d, 30), 2);
        assert_eq!(c.update(50_000, Some(7_000.0), fast, d, 30), 2);
        // A break in the support starts the hold over.
        assert_eq!(c.update(51_000, Some(20_000.0), fast, d, 30), 2);
        assert_eq!(c.update(52_000, Some(9_000.0), fast, d, 30), 2);
        assert_eq!(c.update(53_000, Some(20_000.0), fast, d, 30), 2);
        assert_eq!(c.update(57_999, Some(20_000.0), fast, d, 30), 2);
        assert_eq!(c.update(58_000, Some(20_000.0), fast, d, 30), 1);
    }

    /// ADR-11160 (1): at interval 2 every second tick's input waits for the next one; the first
    /// input, a catch-up past the interval and interval 1 never wait.
    #[test]
    fn a_held_input_leaves_with_the_next_tick() {
        let mut c = InputCadence {
            interval: 2,
            ..InputCadence::default()
        };
        assert!(!c.holds(10), "the first input leaves at once");
        assert!(c.holds(11));
        assert!(!c.holds(12));
        assert!(c.holds(13));
        assert!(!c.holds(16), "a gap past the interval leaves at once");
        c.interval = 1;
        assert!(!c.holds(17));
        assert!(!c.holds(18));
    }

    /// ADR-11022: input redundancy follows the uplink only while it is trimmed; the newest
    /// input always fits, and a datagram's budget is never exceeded.
    #[test]
    fn input_redundancy_is_sized_to_the_uplink_while_it_is_trimmed() {
        let full = (1_100, MAX_INPUT_BUNDLES_PER_SEND);
        assert_eq!(uplink_input_budget(1_100, 20, 30, None), full);
        // A 64 kbit/s uplink (8 kB/s): a quarter of a tick of it (ADR-11088), one bundle.
        assert_eq!(uplink_input_budget(1_100, 20, 30, Some(8_000.0)), (66, 1));
        // A large newest input still fits on its own.
        assert_eq!(uplink_input_budget(1_100, 700, 30, Some(8_000.0)), (709, 1));
        // Never over the datagram.
        assert_eq!(uplink_input_budget(1_100, 20, 30, Some(1_000_000.0)), (1_100, 1));
    }

    /// ADR-16164: a packet train's narrow-path rate trims at once, before any queue stands; a
    /// passive packet-pair reading trims only behind a standing queue, and never with the rate
    /// controller off.
    #[test]
    fn a_passive_capacity_reading_trims_only_behind_a_standing_queue() {
        let threshold = crate::cc::QUEUE_DELAY_THRESHOLD_MS;
        assert!(capacity_reading_trims(true, Some(0.0)));
        assert!(capacity_reading_trims(true, None));
        assert!(!capacity_reading_trims(false, Some(0.0)));
        assert!(!capacity_reading_trims(false, Some(threshold - 1.0)));
        assert!(capacity_reading_trims(false, Some(threshold)));
        assert!(!capacity_reading_trims(false, None));
    }

    /// ADR-11022: a trim is set by a standing queue together with loss random loss does not
    /// explain (either alone never sets it), holds while the full redundancy would not fit it,
    /// and ends once the uplink is no longer overfilled and the full redundancy fits; the
    /// controller off clears it.
    #[test]
    fn an_uplink_trim_is_set_by_overfill_and_ends_when_the_redundancy_fits() {
        let mut t = UplinkTrim::default();
        // 10 % random loss without a queue, burst loss without a queue (a Wi-Fi fade), or a queue
        // without loss (cross traffic on the downlink): no trim.
        assert_eq!(t.update(0, Some(5.0), 0.1, 9_000.0, None, 6_000.0), None);
        assert_eq!(t.update(100, Some(5.0), 0.6, 9_000.0, None, 30_000.0), None);
        assert_eq!(t.update(200, Some(900.0), 0.0, 9_000.0, None, 30_000.0), None);
        // A 64 kbit/s drop-tail uplink offered 32 kB/s queues and loses three quarters: trimmed
        // to what it carried.
        assert_eq!(
            t.update(1_000, Some(400.0), 0.75, 8_000.0, None, 30_000.0),
            Some(8_000.0)
        );
        // The loss clears, but the hold lasts.
        assert_eq!(
            t.update(2_000, Some(0.0), 0.0, 6_000.0, None, 1_000.0),
            Some(8_000.0)
        );
        // After the hold, the full redundancy (30 kB/s) would not fit half of 8 kB/s: still trimmed.
        assert_eq!(
            t.update(5_000, Some(0.0), 0.0, 6_000.0, None, 30_000.0),
            Some(8_000.0)
        );
        // Overfilled again: the trim keeps the lower rate.
        assert_eq!(
            t.update(6_000, Some(40.0), 0.3, 7_000.0, None, 30_000.0),
            Some(7_000.0)
        );
        // After the hold, the full redundancy fits (the acknowledgments came back): it ends once
        // it has fit for `UPLINK_TRIM_RELEASE_MS` (ADR-11088).
        assert_eq!(
            t.update(10_000, Some(0.0), 0.0, 7_000.0, None, 1_500.0),
            Some(7_000.0)
        );
        assert_eq!(
            t.update(
                10_000 + UPLINK_TRIM_RELEASE_MS,
                Some(0.0),
                0.0,
                7_000.0,
                None,
                1_500.0
            ),
            None
        );
        // The controller off clears a trim.
        assert_eq!(
            t.update(11_000, Some(100.0), 0.5, 8_000.0, None, 3_000.0),
            Some(8_000.0)
        );
        assert_eq!(t.update(12_000, None, 0.5, 8_000.0, None, 3_000.0), None);
    }

    /// ADR-11049: a shortfall reading sets a trim at what the path carried, with no queue or loss
    /// reading needed (a link filled from its first packet masks both).
    #[test]
    fn a_held_shortfall_trims_to_what_the_path_carried() {
        let mut t = UplinkTrim::default();
        assert_eq!(
            t.update(0, Some(0.0), 0.0, 9_000.0, Some(6_500.0), 30_000.0),
            Some(6_500.0)
        );
        // It ends like any trim: after the hold, once the full redundancy fits.
        assert_eq!(
            t.update(1_000, Some(0.0), 0.0, 6_000.0, None, 30_000.0),
            Some(6_500.0)
        );
        assert_eq!(
            t.update(4_000, Some(0.0), 0.0, 6_000.0, None, 1_500.0),
            Some(6_500.0)
        );
        assert_eq!(
            t.update(
                4_000 + UPLINK_TRIM_RELEASE_MS,
                Some(0.0),
                0.0,
                6_000.0,
                None,
                1_500.0
            ),
            None
        );
    }

    /// ADR-11088: a trim ends only once an untrimmed send has fit the share at every update for
    /// `UPLINK_TRIM_RELEASE_MS`: a large input remembered at any update starts the wait over, so
    /// a game sending a 1 KiB input every second or so stays trimmed on a thin uplink.
    #[test]
    fn a_trim_ends_only_after_the_redundancy_fits_without_a_break() {
        let mut t = UplinkTrim::default();
        assert_eq!(
            t.update(0, Some(0.0), 0.0, 6_000.0, Some(6_000.0), 30_000.0),
            Some(6_000.0)
        );
        // Small inputs fit a quarter of 6 kB/s from 4 s; a 1 KiB input every 2 s (30 kB/s untrimmed
        // for the tick it is remembered) breaks the fit each time.
        let mut now: u64 = 4_000;
        while now < 40_000 {
            let untrimmed = if (now / 100).is_multiple_of(20) {
                30_000.0
            } else {
                1_200.0
            };
            assert_eq!(
                t.update(now, Some(0.0), 0.0, 6_000.0, None, untrimmed),
                Some(6_000.0),
                "at {now} ms"
            );
            now += 100;
        }
        assert_eq!(t.fits_since_ms, Some(38_100));
        // From then on only small inputs: it ends `UPLINK_TRIM_RELEASE_MS` after the last break.
        while now < 38_100 + UPLINK_TRIM_RELEASE_MS {
            assert_eq!(
                t.update(now, Some(0.0), 0.0, 6_000.0, None, 1_200.0),
                Some(6_000.0),
                "at {now} ms"
            );
            now += 100;
        }
        assert_eq!(t.update(now, Some(0.0), 0.0, 6_000.0, None, 1_200.0), None);
        assert_eq!(t, UplinkTrim::default());
    }

    /// Feeds `meter` rounds of `round_ms` from `from_ms` to `to_ms`, each sending `sent` and
    /// acknowledging `acked` ack-eliciting bytes; returns the last verdict.
    fn rounds(
        meter: &mut ShortfallMeter,
        from_ms: u64,
        to_ms: u64,
        round_ms: u64,
        sent: u64,
        acked: u64,
    ) -> Option<f64> {
        let mut now = from_ms;
        while now < to_ms {
            now += round_ms;
            meter.on_round(now, round_ms, round_ms, sent, acked);
        }
        meter.overfilled()
    }

    /// ADR-11049: a 64 kbit/s uplink offered four times its rate reads overfilled after the 2 s
    /// hold, at what it carried; 10 % random loss never does; a link that carries what it is sent
    /// clears the reading.
    #[test]
    fn a_shortfall_held_two_seconds_reads_overfilled() {
        let mut m = ShortfallMeter::default();
        // 600 ms rounds, 19.2 kB sent (32 kB/s), 4.8 kB acknowledged (8 kB/s).
        assert_eq!(
            rounds(&mut m, 0, 1_800, 600, 19_200, 4_800),
            None,
            "inside the hold"
        );
        let carried = rounds(&mut m, 1_800, 3_000, 600, 19_200, 4_800).expect("overfilled");
        assert!((carried - 8_000.0).abs() < 1.0, "{carried}");
        // The trimmed sender fits the link: the reading clears once the overfilled rounds have
        // left the one-second window.
        assert!(rounds(&mut m, 3_000, 3_600, 600, 4_000, 4_000).is_some());
        assert_eq!(rounds(&mut m, 3_600, 4_200, 600, 4_000, 4_000), None);
        // 10 % random loss: never short.
        let mut m = ShortfallMeter::default();
        assert_eq!(rounds(&mut m, 0, 20_000, 50, 1_000, 900), None);
    }

    /// ADR-11049: fades (bad-wifi's 0.6 s total-loss gaps every few seconds) never read as an
    /// overfilled uplink: the round a gap stretches ends the reading, and what the gap lost
    /// leaves the window with it.
    #[test]
    fn fades_never_read_as_an_overfilled_uplink() {
        let mut m = ShortfallMeter::default();
        let mut now = 0;
        for _ in 0..12 {
            // 4 s of a link that carries its 50 ms rounds, with half the bytes of each round in
            // the first second after a fade lost to the tail of it (worse than a real one) ...
            for i in 0..80 {
                now += 50;
                let acked = if i < 20 { 500 } else { 1_000 };
                m.on_round(now, 50, 50, 1_000, acked);
                assert_eq!(m.overfilled(), None, "at {now} ms");
            }
            // ... then a 0.6 s fade: no acknowledgment, so the next round ends 650 ms later.
            now += 650;
            m.on_round(now, 650, 50, 13_000, 1_000);
            assert_eq!(m.overfilled(), None, "after the fade at {now} ms");
        }
        // A round with no acknowledgment at all is a gap too.
        let mut m = ShortfallMeter::default();
        rounds(&mut m, 0, 1_900, 100, 2_000, 400);
        m.on_round(2_000, 100, 100, 2_000, 0);
        assert_eq!(rounds(&mut m, 2_000, 3_900, 100, 2_000, 400), None);
    }

    /// ADR-11049: a trimmed bundle keeps the newest [`UPLINK_TRIM_MIN_INPUTS`] inputs whatever the
    /// trim's rate.
    #[test]
    fn a_trimmed_bundle_keeps_its_newest_inputs() {
        let mut h = InputHistory::<u32>::new(MAX_BUNDLE_INPUTS);
        for tick in 0..10u64 {
            h.push(tick, 7);
        }
        let floor = h.newest_bytes(UPLINK_TRIM_MIN_INPUTS);
        assert_eq!(
            floor,
            UPLINK_TRIM_MIN_INPUTS * encoded_len(&7u32).expect("encodes")
        );
        // A trim rate of 1 byte per second still leaves the floor.
        let (budget, bundles) = uplink_input_budget(1_100, floor, 30, Some(1.0));
        assert_eq!(bundles, 1);
        let b = h.bundles_within(budget, bundles);
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].inputs.len(), UPLINK_TRIM_MIN_INPUTS);
        assert_eq!(b[0].last_tick(), Some(9));
        // Untrimmed, one send carries all ten in one bundle (none has ridden yet, so a copy
        // count of 2 asks for no second bundle: the first already holds them all).
        let one = encoded_len(&7u32).expect("encodes");
        assert_eq!(
            h.send_bytes(1_100, MAX_INPUT_BUNDLES_PER_SEND, 2),
            BUNDLE_HEADER_BYTES + 10 * one
        );
        // Cut to 3 inputs a bundle, the copy count asks for the older ones in more bundles:
        // 3, 3, 3 and 1 inputs in four.
        let three = BUNDLE_HEADER_BYTES + 3 * one;
        assert_eq!(
            h.send_bytes(three, MAX_INPUT_BUNDLES_PER_SEND, 2),
            4 * BUNDLE_HEADER_BYTES + 10 * one
        );
    }

    #[test]
    fn buffer_accepts_out_of_order_and_rejects_stale() {
        let mut b = InputBuffer::new(4);
        assert!(b.insert(5, 'e'));
        assert!(b.insert(3, 'c'));
        assert!(!b.insert(5, 'x'), "duplicate");
        assert_eq!(b.take(3), Some('c'));
        assert!(!b.insert(2, 'b'), "already simulated");
        assert_eq!(b.take(4), None, "never arrived");
        assert_eq!(b.take(5), Some('e'));
    }

    #[test]
    fn full_buffer_evicts_oldest_not_newest() {
        let mut b = InputBuffer::new(2);
        assert!(b.insert(10, 1));
        assert!(b.insert(11, 2));
        assert!(!b.insert(9, 0), "older than everything held");
        assert!(b.insert(12, 3));
        assert_eq!(b.first_tick(), Some(11));
    }

    #[test]
    fn driver_collects_in_peer_order_and_counts_misses() {
        let mut d: TickDriver<u32> = TickDriver::new(8);
        d.add_peer(PeerId(2));
        d.add_peer(PeerId(1));
        d.push_input(PeerId(1), 0, 10);
        d.push_input(PeerId(2), 0, 20);
        d.push_input(PeerId(1), 1, 11);
        assert!(d.all_ready_for(0));
        assert!(!d.all_ready_for(1));
        let mut seen = Vec::new();
        d.advance(|tick, inputs| {
            seen.push((tick, inputs.iter().map(|(p, i)| (p.0, *i)).collect::<Vec<_>>()))
        });
        d.advance(|tick, inputs| {
            seen.push((tick, inputs.iter().map(|(p, i)| (p.0, *i)).collect::<Vec<_>>()))
        });
        assert_eq!(seen, vec![(0, vec![(1, 10), (2, 20)]), (1, vec![(1, 11)])]);
        assert_eq!(d.missed(PeerId(2)), 1);
        assert_eq!(d.tick(), 2);
        assert_eq!(d.inputs_at(0).map(|i| i.len()), Some(2));
        assert!(!d.push_input(PeerId(1), 1, 99), "past tick refused");
    }

    /// A partner game's case (ADR-7892): A and B are registered, A sent tick 0, B is leaving cleanly and its
    /// removal tick is not reached yet. The live set [A] is ready; the full set is not; nothing is
    /// consumed by asking.
    #[test]
    fn selected_set_readiness_ignores_a_leaving_peer() {
        let (a, b) = (PeerId(1), PeerId(2));
        let mut d: TickDriver<u32> = TickDriver::new(8);
        d.add_peer(a);
        d.add_peer(b);
        assert!(d.push_input(a, 0, 7));
        assert!(!d.all_ready_for(0), "B has nothing for tick 0");
        assert!(d.ready_for(0, [a]), "the live set [A] is ready");
        assert!(!d.ready_for(0, [a, b]));
        assert!(!d.ready_for(0, [b]));
        assert!(d.has_input(a, 0));
        assert!(!d.has_input(b, 0));
        assert!(!d.has_input(a, 1), "nothing for tick 1 yet");
        assert!(!d.ready_for(1, [a]));
        for _ in 0..3 {
            assert!(d.ready_for(0, vec![a]), "asking is repeatable");
        }
        assert_eq!(d.missed(a), 0, "asking counts no miss");
        assert_eq!(d.missed(b), 0);
        let inputs = d.advance(|_, _| {});
        assert_eq!(inputs.get(&a), Some(&7), "asking consumed nothing");
        assert!(!inputs.contains_key(&b));
        assert_eq!(d.missed(b), 1, "B is still registered until the game removes it");
        assert!(!d.has_input(a, 0), "tick 0 was consumed");
    }

    #[test]
    fn selected_set_readiness_edges() {
        let mut d: TickDriver<u32> = TickDriver::new(8);
        assert!(!d.ready_for(0, []), "an empty set is not ready");
        assert!(!d.has_input(PeerId(9), 0), "unknown peer");
        d.add_peer(PeerId(1));
        assert!(
            !d.ready_for(0, []),
            "an empty set is not ready, like all_ready_for"
        );
        assert!(!d.ready_for(0, [PeerId(9)]), "an unregistered peer is not ready");
        assert!(d.push_input(PeerId(1), 0, 1));
        assert!(!d.ready_for(0, [PeerId(1), PeerId(9)]));
        assert!(d.ready_for(0, [PeerId(1), PeerId(1)]), "duplicates are fine");
        d.remove_peer(PeerId(1));
        assert!(!d.has_input(PeerId(1), 0), "removal drops the buffer");
        assert!(!d.ready_for(0, [PeerId(1)]));
    }

    #[test]
    fn redundant_bundles_heal_a_lost_packet() {
        let mut client = InputHistory::new(3);
        let mut server: TickDriver<u32> = TickDriver::new(16);
        server.add_peer(PeerId(1));
        for tick in 0..10u64 {
            client.push(tick, tick as u32 * 7);
            let bundle = client.bundle().expect("non-empty");
            let mut w = WireWriter::new();
            bundle.encode(&mut w);
            let bytes = w.finish();
            if tick == 4 || tick == 5 {
                continue; // two packets in a row lost
            }
            let back = InputBundle::<u32>::decode(&mut WireReader::new(&bytes)).expect("valid");
            for (t, input) in back.iter() {
                server.push_input(PeerId(1), t, *input);
            }
        }
        for _ in 0..10 {
            server.advance(|_, _| {});
        }
        assert_eq!(
            server.missed(PeerId(1)),
            0,
            "redundancy 3 covers two lost packets"
        );
    }

    #[test]
    fn oversized_bundle_keeps_the_newest_inputs_at_their_ticks() {
        let bundle = InputBundle {
            first_tick: 100,
            inputs: (0..40u32).collect(),
        };
        let mut w = WireWriter::new();
        bundle.encode(&mut w);
        let bytes = w.finish();
        let back = InputBundle::<u32>::decode(&mut WireReader::new(&bytes)).expect("valid");
        let pairs: Vec<(u64, u32)> = back.iter().map(|(t, i)| (t, *i)).collect();
        assert_eq!(pairs.len(), MAX_BUNDLE_INPUTS);
        assert_eq!(pairs[0], (108, 8));
        assert_eq!(pairs[31], (139, 39));
    }

    #[test]
    fn far_future_inputs_cannot_crowd_out_current_ones() {
        let mut d: TickDriver<u32> = TickDriver::new(8);
        d.add_peer(PeerId(1));
        for tick in 1_000..1_100 {
            assert!(!d.push_input(PeerId(1), tick, 0), "beyond the buffer horizon");
        }
        assert!(
            !d.push_input(PeerId(1), 8, 0),
            "exactly one buffer ahead is refused"
        );
        assert!(d.push_input(PeerId(1), 0, 42));
        let inputs = d.advance(|_, _| {});
        assert_eq!(inputs.get(&PeerId(1)), Some(&42));
    }

    #[test]
    fn hostile_bundle_is_an_error() {
        let mut w = WireWriter::new();
        w.u64(0);
        w.u8(200);
        let bytes = w.finish();
        assert!(InputBundle::<u32>::decode(&mut WireReader::new(&bytes)).is_err());
        let mut w = WireWriter::new();
        w.u64(0);
        w.u8(3);
        w.u32(1);
        let bytes = w.finish();
        assert!(
            InputBundle::<u32>::decode(&mut WireReader::new(&bytes)).is_err(),
            "truncated"
        );
    }

    /// A sample of `n` payload bytes (`Vec<u8>` encodes as `len u16 | bytes`).
    fn sample(n: usize, tag: u8) -> Vec<u8> {
        vec![tag; n]
    }

    fn encoded(bundle: &InputBundle<Vec<u8>>) -> usize {
        let mut w = WireWriter::new();
        bundle.encode(&mut w);
        w.finish().len()
    }

    /// ADR-11160 (3): the inputs of an acknowledged bundle are dropped and never remembered
    /// again; an older input it did not hold stays; the server's feedback still acknowledges
    /// through the rest, and an acknowledgment through them forgets them.
    #[test]
    fn delivered_inputs_are_not_repeated() {
        let mut h = InputHistory::new(15);
        for tick in 10..20u64 {
            h.push(tick, sample(8, tick as u8));
        }
        h.delivered(14, 19);
        assert_eq!(h.len(), 4, "10..=13 stay: the bundle did not hold them");
        assert_eq!(h.newest_tick(), Some(13));
        // A delivered tick handed over again is not remembered (the server has its first copy).
        h.push(16, sample(8, 99));
        assert_eq!(h.len(), 4);
        h.push(20, sample(8, 20));
        assert_eq!(h.newest_tick(), Some(20));
        let b = h.bundle().expect("inputs");
        assert_eq!(
            (b.first_tick, b.inputs.len()),
            (20, 1),
            "the run after the delivered gap"
        );
        // The feedback acknowledges through 13: what is left is 20.
        h.ack_through(13);
        assert_eq!(h.len(), 1);
        // A delivery at or before the acknowledged tick changes nothing.
        h.delivered(5, 13);
        assert_eq!(h.len(), 1);
        // A later acknowledgment through the delivered ticks forgets them.
        h.ack_through(19);
        assert_eq!(h.len(), 1, "20 stays");
        assert!(h.delivered.is_empty());
    }

    /// Delivery bookkeeping accepts any inclusive tick range without overflowing, and
    /// retains at most the documented window even at the last representable tick.
    #[test]
    fn delivery_ranges_are_bounded_at_tick_extremes() {
        let mut h = InputHistory::<u32>::new(15);
        h.delivered(0, u64::MAX);
        assert_eq!(h.delivered.len(), MAX_UNACKED_INPUTS);
        assert!(h.delivered.contains(&u64::MAX));
        h.push(u64::MAX, 1);
        assert!(h.is_empty(), "a delivered final tick is not remembered again");
        h.ack_through(u64::MAX);
        assert!(
            h.delivered.is_empty(),
            "acknowledging the final tick clears all deliveries"
        );
        h.delivered(u64::MAX, u64::MAX);
        assert!(
            h.delivered.is_empty(),
            "no tick follows the final acknowledged tick"
        );

        let mut h = InputHistory::<u32>::new(15);
        h.delivered(0, 63);
        h.delivered(64, 127);
        assert_eq!(h.delivered.len(), MAX_UNACKED_INPUTS);
        let before = h.delivered.clone();
        h.delivered(128, 127);
        assert_eq!(h.delivered, before, "an inverted range changes nothing");

        let mut h = InputHistory::<u32>::new(15);
        h.delivered(1_000, 1_001);
        h.delivered(0, 63);
        assert_eq!(
            h.delivered.len(),
            2,
            "an older delivery cannot move the window backward"
        );
        assert!(h.delivered.contains(&1_000));
        assert!(h.delivered.contains(&1_001));
    }

    /// A refused send that tried to restart tick numbering must restore the complete
    /// history, including datagram deliveries that have not yet had contiguous feedback.
    #[test]
    fn undoing_a_tick_restart_preserves_deliveries() {
        let mut h = InputHistory::new(15);
        h.push(100, 1u32);
        h.push(101, 2);
        h.push(102, 3);
        h.delivered(101, 102);
        let delivered = h.delivered.clone();
        let undo = h.push_undoable(0, 4);
        assert!(
            h.delivered.is_empty(),
            "a successful restart forgets old deliveries"
        );
        h.undo(undo);
        assert_eq!(h.delivered, delivered, "a failed restart restores old deliveries");
        assert_eq!(h.newest_tick(), Some(100));
        h.push(101, 99);
        assert_eq!(h.newest_tick(), Some(100), "the server already has tick 101");
        assert_eq!(h.get(100), Some(&1));
    }

    #[test]
    fn small_inputs_keep_the_whole_history_in_one_bundle() {
        let mut h = InputHistory::new(15);
        for tick in 0..20u64 {
            h.push(tick, sample(8, tick as u8));
        }
        let full = h.bundle().expect("inputs");
        assert_eq!(
            h.bundle_within(1153),
            Some(full.clone()),
            "same as the unbounded bundle"
        );
        let all = h.bundles_within(1153, MAX_INPUT_BUNDLES_PER_SEND);
        assert_eq!(all, vec![full], "one datagram, no extra bundles");
    }

    #[test]
    fn large_inputs_split_newest_first_within_the_budget() {
        // The partner game shape: a 548-byte sample, 15 remembered, a 1153-byte bundle budget.
        let mut h = InputHistory::new(15);
        for tick in 0..15u64 {
            h.push(100 + tick, sample(546, tick as u8));
        }
        let newest = h.bundle_within(1153).expect("one fits");
        assert_eq!(newest.inputs.len(), 2, "9 + 2 * 548 fits, 9 + 3 * 548 does not");
        assert_eq!(newest.first_tick, 113);
        assert!(encoded(&newest) <= 1153);
        let bundles = h.bundles_within(1153, MAX_INPUT_BUNDLES_PER_SEND);
        assert_eq!(bundles.len(), MAX_INPUT_BUNDLES_PER_SEND);
        let firsts: Vec<u64> = bundles.iter().map(|b| b.first_tick).collect();
        assert_eq!(firsts, vec![113, 111, 109, 107], "consecutive runs, newest first");
        for b in &bundles {
            assert!(encoded(b) <= 1153, "every bundle fits");
            for (tick, input) in b.iter() {
                assert_eq!(input[0], (tick - 100) as u8, "each input at its own tick");
            }
        }
    }

    #[test]
    fn an_input_larger_than_the_budget_is_skipped_not_a_wall() {
        let mut h = InputHistory::new(15);
        h.push(0, sample(8, 0));
        h.push(1, sample(4000, 1));
        assert_eq!(h.bundle_within(1153), None, "too large on its own");
        let older = h.bundles_within(1153, MAX_INPUT_BUNDLES_PER_SEND);
        assert_eq!(older.len(), 1, "the inputs before it still go");
        assert_eq!((older[0].first_tick, older[0].inputs.len()), (0, 1));
        h.push(2, sample(8, 2));
        let bundles = h.bundles_within(1153, MAX_INPUT_BUNDLES_PER_SEND);
        let runs: Vec<(u64, usize)> = bundles.iter().map(|b| (b.first_tick, b.inputs.len())).collect();
        assert_eq!(
            runs,
            vec![(2, 1), (0, 1)],
            "newest first, the large input skipped"
        );
        assert_eq!(h.bundle_within(1153).map(|b| b.first_tick), Some(2));
        assert_eq!(InputHistory::<Vec<u8>>::new(4).bundle_within(1153), None, "empty");
    }

    /// ADR-11088: under a trim, an older input larger than the trim's share of one send is not
    /// carried again. thin-64k-128k's game puts a 0.5-1 KiB command sample in 3 % of its inputs;
    /// the 3-input floor (ADR-11049) sent each in three consecutive datagrams, about 3 KB in
    /// 100 ms on an 8 kB/s uplink. The newest input still rides whatever its size, with the
    /// small inputs before it, and small inputs keep the whole floor.
    #[test]
    fn a_trimmed_send_does_not_repeat_a_large_older_input() {
        let share = uplink_share_per_send(30, 8_000.0);
        assert_eq!(share, 66);
        let small = encoded_len(&vec![1u8; 2]).expect("encodes");
        let large = encoded_len(&vec![3u8; 700]).expect("encodes");
        let mut h = InputHistory::<Vec<u8>>::new(MAX_BUNDLE_INPUTS);
        h.push(0, vec![1; 2]);
        h.push(1, vec![2; 2]);
        // Only small inputs: the floor is the newest three, as before.
        assert_eq!(h.newest_bytes_within(UPLINK_TRIM_MIN_INPUTS, share), 2 * small);
        h.push(2, vec![3; 700]);
        // The large input is the newest: it rides, with the two small ones before it.
        let floor = h.newest_bytes_within(UPLINK_TRIM_MIN_INPUTS, share);
        assert_eq!(floor, large + 2 * small);
        assert_eq!(floor, h.newest_bytes(UPLINK_TRIM_MIN_INPUTS));
        let (budget, bundles) = uplink_input_budget(1_100, floor, 30, Some(8_000.0));
        let sent = h.bundles_for_send(budget, bundles, 1);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].first_tick, 0);
        assert_eq!(sent[0].inputs.len(), 3);
        // The next tick: the floor stops at the large input, so the send carries the newest only.
        h.push(3, vec![4; 2]);
        let floor = h.newest_bytes_within(UPLINK_TRIM_MIN_INPUTS, share);
        assert_eq!(floor, small);
        let (budget, bundles) = uplink_input_budget(1_100, floor, 30, Some(8_000.0));
        assert_eq!((budget, bundles), (share, 1));
        let sent = h.bundles_for_send(budget, bundles, 1);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].first_tick, 3, "the large input is not carried again");
        assert_eq!(sent[0].inputs.len(), 1);
        // The ADR-11049 floor would have carried it a second time.
        let old = h.newest_bytes(UPLINK_TRIM_MIN_INPUTS);
        assert!(old >= large);
        let (budget, bundles) = uplink_input_budget(1_100, old, 30, Some(8_000.0));
        assert_eq!(h.bundles_within(budget, bundles)[0].first_tick, 1);
        // An empty history has no floor.
        assert_eq!(InputHistory::<Vec<u8>>::new(4).newest_bytes_within(3, share), 0);
    }

    #[test]
    fn undo_restores_the_history_exactly() {
        let mut h = InputHistory::new(3);
        for tick in 0..3u64 {
            h.push(tick, tick as u32);
        }
        let before = h.bundle();
        let undo = h.push_undoable(3, 3);
        assert_eq!(
            h.bundle().map(|b| b.first_tick),
            Some(1),
            "the oldest was evicted"
        );
        h.undo(undo);
        assert_eq!(h.bundle(), before, "eviction undone");
        // ADR-8312: a gap keeps the older run (the oldest input is evicted for room).
        let undo = h.push_undoable(9, 9);
        assert_eq!(h.len(), 3, "a gap keeps the run");
        assert_eq!(h.bundle().map(|b| b.first_tick), Some(9));
        h.undo(undo);
        assert_eq!(h.bundle(), before, "gap push undone");
        assert_eq!(h.len(), 3);
        // A far older tick (a new numbering) restarts it; undo restores it.
        let mut far = InputHistory::new(3);
        far.push(1_000, 1u32);
        far.push(1_001, 2);
        let kept = far.bundle();
        let undo = far.push_undoable(5, 5);
        assert_eq!(far.len(), 1, "a new numbering restarted the history");
        far.undo(undo);
        assert_eq!(far.bundle(), kept, "restart undone");
        let undo = h.push_undoable(3, 3);
        h.undo(undo);
        h.push(3, 3);
        assert_eq!(h.newest_tick(), Some(3), "the next push still extends the run");
        assert_eq!(h.bundle().map(|b| b.inputs), Some(vec![1, 2, 3]));
    }

    #[test]
    fn reliable_input_round_trips_and_refuses_hostile_bytes() {
        let bytes = encode_reliable_input(3, 77, &sample(4096, 5)).expect("fits");
        let mut r = WireReader::new(&bytes);
        assert_eq!(r.u8(), Ok(3));
        let (tick, input) = decode_reliable_input::<Vec<u8>>(&mut r).expect("valid");
        assert_eq!((tick, input), (77, sample(4096, 5)));
        assert!(matches!(
            encode_reliable_input(3, 0, &sample(MAX_RELIABLE_INPUT_BYTES, 0)),
            Err(crate::connection::SendError::TooLarge { .. })
        ));
        // Over the limit: refused before the input decoder runs.
        let mut w = WireWriter::new();
        w.u64(1);
        w.raw(&vec![0u8; MAX_RELIABLE_INPUT_BYTES + 1]);
        let over = w.finish();
        assert_eq!(
            decode_reliable_input::<Vec<u8>>(&mut WireReader::new(&over)).map(|_| ()),
            Err(WireError::TooLong {
                len: MAX_RELIABLE_INPUT_BYTES + 1,
                max: MAX_RELIABLE_INPUT_BYTES
            })
        );
        // Truncated tick, truncated input, trailing bytes: malformed, not over the cap.
        for bad in [
            vec![1u8, 2, 3],
            {
                let mut w = WireWriter::new();
                w.u64(1);
                w.u16(2);
                w.finish()
            },
            {
                let mut w = WireWriter::new();
                w.u64(1);
                w.u32(5);
                w.u8(9);
                w.finish()
            },
        ] {
            let got = decode_reliable_input::<u32>(&mut WireReader::new(&bad)).map(|_| ());
            assert!(got.is_err(), "{bad:?}");
            assert!(!matches!(got, Err(WireError::TooLong { .. })), "{got:?}");
        }
    }

    /// A per-tick input with counted presses and an analog value (spec 120 § 6.3).
    #[derive(Debug, Clone, Copy, PartialEq, Default)]
    struct Pad {
        x: i8,
        presses: u8,
    }

    impl NetCodec for Pad {
        fn encode(&self, w: &mut WireWriter) {
            w.u8(self.x as u8);
            w.u8(self.presses);
        }
        fn decode(r: &mut WireReader<'_>) -> Result<Self, WireError> {
            Ok(Self {
                x: r.u8()? as i8,
                presses: r.u8()?,
            })
        }

        fn merge_late(late: Self, next: Self) -> Self {
            merge_pad(late, next)
        }
    }

    fn merge_pad(late: Pad, next: Pad) -> Pad {
        Pad {
            x: next.x,
            presses: late.presses.saturating_add(next.presses),
        }
    }

    #[test]
    fn a_late_input_merges_into_the_next_tick_once() {
        let mut d: TickDriver<Pad> = TickDriver::new(8);
        d.set_late_merge(Some(merge_pad));
        d.add_peer(PeerId(1));
        d.push_input(PeerId(1), 0, Pad { x: 1, presses: 0 });
        d.advance(|_, _| {});
        // Tick 1 runs without the peer's input; it arrives later with a press, twice.
        d.advance(|_, _| {});
        assert_eq!(d.missed(PeerId(1)), 1);
        assert!(
            d.push_input(PeerId(1), 1, Pad { x: 2, presses: 1 }),
            "late, merged"
        );
        assert!(
            !d.push_input(PeerId(1), 1, Pad { x: 2, presses: 1 }),
            "a duplicate merges nothing"
        );
        assert!(
            !d.push_input(PeerId(1), 0, Pad { x: 9, presses: 1 }),
            "tick 0 was not missed"
        );
        d.push_input(PeerId(1), 2, Pad { x: 3, presses: 1 });
        let inputs = d.advance(|_, _| {});
        assert_eq!(
            inputs.get(&PeerId(1)),
            Some(&Pad { x: 3, presses: 2 }),
            "both presses kept, the newest analog value"
        );
        assert_eq!(d.late_merged(PeerId(1)), 1);
        // A late input for a tick that has no input of its own is used as it is.
        d.advance(|_, _| {});
        assert!(d.push_input(PeerId(1), 3, Pad { x: 4, presses: 1 }));
        let inputs = d.advance(|_, _| {});
        assert_eq!(inputs.get(&PeerId(1)), Some(&Pad { x: 4, presses: 1 }));
    }

    #[test]
    fn without_a_late_merge_late_inputs_are_dropped() {
        let mut d: TickDriver<Pad> = TickDriver::new(8);
        d.add_peer(PeerId(1));
        d.advance(|_, _| {});
        assert!(!d.push_input(PeerId(1), 0, Pad { x: 1, presses: 1 }));
        assert_eq!(d.advance(|_, _| {}).get(&PeerId(1)), None);
        assert_eq!(d.late_merged(PeerId(1)), 0);
    }

    #[test]
    fn resuming_further_on_drops_late_inputs_from_before_it() {
        let mut d: TickDriver<Pad> = TickDriver::new(8);
        d.set_late_merge(Some(merge_pad));
        d.add_peer(PeerId(1));
        // Ticks 0 and 1 run without the peer's input; tick 0's arrives late and waits to merge.
        d.advance(|_, _| {});
        d.advance(|_, _| {});
        assert!(d.push_input(PeerId(1), 0, Pad { x: 1, presses: 1 }));
        d.resume_at(30);
        assert!(
            !d.push_input(PeerId(1), 1, Pad { x: 2, presses: 1 }),
            "a tick before the resume is not merged after it"
        );
        d.push_input(PeerId(1), 30, Pad { x: 3, presses: 0 });
        let inputs = d.advance(|t, _| assert_eq!(t, 30));
        assert_eq!(
            inputs.get(&PeerId(1)),
            Some(&Pad { x: 3, presses: 0 }),
            "the waiting late press from before the resume is dropped"
        );
        assert_eq!(d.missed(PeerId(1)), 2, "the moved-over ticks are not missed");
    }

    #[test]
    fn resuming_at_the_same_tick_keeps_late_inputs() {
        let mut d: TickDriver<Pad> = TickDriver::new(8);
        d.set_late_merge(Some(merge_pad));
        d.add_peer(PeerId(1));
        d.advance(|_, _| {});
        d.resume_at(1);
        assert!(d.push_input(PeerId(1), 0, Pad { x: 1, presses: 1 }));
        let inputs = d.advance(|t, _| assert_eq!(t, 1));
        assert_eq!(inputs.get(&PeerId(1)), Some(&Pad { x: 1, presses: 1 }));
    }

    /// The partner scenario on the `TickDriver` path (spec 120 § 6.3): four peers at 0, 6, 12 and 18
    /// ticks (0-300 ms at 60 Hz) plus 0-2 ticks of jitter, Gilbert-Elliott loss bursts, 5 %
    /// duplicates and a one-second blackout whose packets are queued and flushed. Each client
    /// stamps its input a fixed lead ahead and repeats its last [`MAX_BUNDLE_INPUTS`] inputs per
    /// packet; presses come one tick at a time. Every press that reached the server in some copy
    /// reaches the simulation exactly once, and with that redundancy every press reaches the server.
    #[test]
    fn late_inputs_under_latency_bursts_a_blackout_and_duplicates_keep_every_press() {
        const TICKS: u64 = 6_000;
        const LEAD: u64 = 3;
        for seed in [7u64, 8, 9] {
            let mut rng = crate::testing::SplitMix64::new(seed);
            let mut d: TickDriver<Pad> = TickDriver::new(64);
            d.set_late_merge(Some(<Pad as NetCodec>::merge_late));
            let peers: Vec<PeerId> = (1..=4).map(PeerId).collect();
            let mut histories: Vec<InputHistory<Pad>> = peers
                .iter()
                .map(|_| InputHistory::new(MAX_BUNDLE_INPUTS))
                .collect();
            let mut issued = [0u64; 4];
            // Presses (peer index, tick) the server received in at least one copy.
            let mut arrived: BTreeSet<(usize, u64)> = BTreeSet::new();
            let mut applied = [0u64; 4];
            let mut bad = [false; 4];
            // (arrival tick, peer index, bundle)
            let mut in_flight: Vec<(u64, usize, InputBundle<Pad>)> = Vec::new();
            for p in &peers {
                d.add_peer(*p);
            }
            for now in 0..TICKS {
                // Each client builds the input for `now + LEAD` and sends its bundle.
                for (i, h) in histories.iter_mut().enumerate() {
                    let press = now > 60 && now + 200 < TICKS && rng.next_u64().is_multiple_of(12);
                    issued[i] += u64::from(press);
                    h.push(
                        now + LEAD,
                        Pad {
                            x: (now % 7) as i8,
                            presses: u8::from(press),
                        },
                    );
                    bad[i] = if bad[i] {
                        rng.next_f64() >= 0.3
                    } else {
                        rng.next_f64() < 0.01
                    };
                    let loss = if bad[i] { 0.6 } else { 0.01 };
                    if rng.next_f64() < loss {
                        continue;
                    }
                    let Some(bundle) = h.bundle() else { continue };
                    let latency = 6 * i as u64 + rng.next_u64() % 3;
                    let blackout = if (3_000..3_060).contains(&now) {
                        3_060 - now
                    } else {
                        0
                    };
                    let at = now + latency + blackout;
                    if rng.next_f64() < 0.05 {
                        in_flight.push((at + 1, i, bundle.clone()));
                    }
                    in_flight.push((at, i, bundle));
                }
                // Deliver what is due, then simulate the tick.
                in_flight.sort_by_key(|(at, i, _)| (*at, *i));
                let due: Vec<(u64, usize, InputBundle<Pad>)> = in_flight
                    .iter()
                    .filter(|(at, _, _)| *at <= now)
                    .cloned()
                    .collect();
                in_flight.retain(|(at, _, _)| *at > now);
                for (_, i, bundle) in due {
                    for (tick, input) in bundle.iter() {
                        if input.presses > 0 {
                            arrived.insert((i, tick));
                        }
                        d.push_input(peers[i], tick, *input);
                    }
                }
                let inputs = d.advance(|_, _| {});
                for (i, p) in peers.iter().enumerate() {
                    applied[i] += inputs.get(p).map_or(0, |pad| u64::from(pad.presses));
                }
            }
            for i in 0..4 {
                let received = arrived.iter().filter(|(p, _)| *p == i).count() as u64;
                assert!(issued[i] > 300, "seed {seed} peer {i}: {} presses", issued[i]);
                assert_eq!(
                    applied[i], received,
                    "seed {seed} peer {i}: presses applied vs received ({} issued)",
                    issued[i]
                );
                assert_eq!(
                    received, issued[i],
                    "seed {seed} peer {i}: presses received vs issued"
                );
            }
            assert!(
                d.late_merged(PeerId(4)) > 0,
                "seed {seed}: the far peer's inputs came late"
            );
        }
    }

    #[test]
    fn clock_steps_whole_ticks_and_caps_catch_up() {
        let mut c = TickClock::new(30, 4);
        assert_eq!(c.advance(20), 0);
        assert_eq!(c.advance(20), 1, "40 ms is one 33.3 ms tick");
        assert_eq!(c.advance(1000), 4, "catch-up capped");
        assert_eq!(c.advance(0), 0, "the rest of the stall was dropped");
        let mut wild = TickClock::new(u32::MAX, 1);
        assert_eq!(
            wild.tick_rate_hz(),
            1000,
            "absurd rates are clamped, never a zero-length tick"
        );
        assert_eq!(wild.advance(5), 1);
    }

    // ---- spec 120 § 6.1 (ADR-8312) ----

    fn ticks(h: &InputHistory<u32>, max_bytes: usize) -> Vec<Vec<u64>> {
        h.bundles_within(max_bytes, 8)
            .iter()
            .map(|b| b.iter().map(|(t, _)| t).collect())
            .collect()
    }

    #[test]
    fn a_gap_keeps_the_older_run_as_a_second_bundle() {
        let mut h = InputHistory::new(8);
        for t in 10..15u64 {
            h.push(t, t as u32);
        }
        h.push(17, 17); // 15 and 16 skipped (a clock step): the run 10..=14 is still useful
        assert_eq!(h.len(), 6);
        assert_eq!(ticks(&h, 1200), vec![vec![17], vec![10, 11, 12, 13, 14]]);
        assert_eq!(h.bundle().map(|b| (b.first_tick, b.inputs)), Some((17, vec![17])));
    }

    #[test]
    fn a_repeated_tick_keeps_its_first_input_and_an_older_tick_is_inserted() {
        let mut h = InputHistory::new(8);
        h.push(5, 50u32);
        h.push(6, 60);
        h.push(6, 61); // a second frame inside tick 6
        h.push(4, 40); // a late sample for an older tick
        assert_eq!(h.len(), 3);
        let b = h.bundle().expect("bundle");
        assert_eq!((b.first_tick, b.inputs), (4, vec![40, 50, 60]));
    }

    #[test]
    fn acknowledged_inputs_are_never_sent_again() {
        let mut h = InputHistory::new(MAX_BUNDLE_INPUTS);
        for t in 0..8u64 {
            h.push(t, t as u32);
        }
        h.ack_through(5);
        assert_eq!(ticks(&h, 1200), vec![vec![6, 7]]);
        h.ack_through(3); // reordered older feedback: no effect
        assert_eq!(h.acked_through(), Some(5));
        // A long burst: the 32 newest unacknowledged inputs are kept and all ride in one bundle.
        for t in 8..48u64 {
            h.push(t, t as u32);
        }
        assert_eq!(h.len(), MAX_BUNDLE_INPUTS);
        assert_eq!(ticks(&h, 1200), vec![(16..48).collect::<Vec<_>>()]);
        h.push(4, 4); // already acknowledged
        assert_eq!(h.len(), MAX_BUNDLE_INPUTS);
        h.ack_through(40);
        assert_eq!(ticks(&h, 1200), vec![(41..48).collect::<Vec<_>>()]);
    }

    /// A configured redundancy below the loss-aware copy count is raised to it.
    #[test]
    fn the_loss_aware_count_raises_a_low_redundancy() {
        let mut h = InputHistory::new(1);
        for t in 0..5u64 {
            h.push(t, t as u32);
        }
        assert_eq!(h.len(), 1);
        h.set_copies_floor(loss_aware_copies(0.05));
        for t in 5..10u64 {
            h.push(t, t as u32);
        }
        assert_eq!(ticks(&h, 1200), vec![vec![7, 8, 9]], "5 % loss: 3 copies");
        h.set_copies_floor(loss_aware_copies(0.0));
        h.push(10, 10);
        assert_eq!(h.len(), 1, "a clean link keeps the configured 1");
    }

    #[test]
    fn loss_aware_copies_reach_a_residual_loss_of_a_thousandth() {
        assert_eq!(loss_aware_copies(0.0), 1);
        assert_eq!(loss_aware_copies(0.01), 2);
        assert_eq!(loss_aware_copies(0.05), 3);
        assert_eq!(loss_aware_copies(0.1), 3);
        assert_eq!(loss_aware_copies(0.2), 5);
        assert_eq!(loss_aware_copies(0.5), 10);
        assert_eq!(loss_aware_copies(f64::NAN), 10);
        for loss in [0.01, 0.03, 0.05, 0.1, 0.2, 0.3] {
            let n = i32::from(loss_aware_copies(loss));
            assert!(loss.powi(n) <= RESIDUAL_INPUT_LOSS + 1e-12, "{loss}: {n}");
            assert!(
                loss.powi(n - 1) > RESIDUAL_INPUT_LOSS,
                "{loss}: {n} is the smallest"
            );
        }
    }

    /// Inputs that need a whole bundle each: older bundles are sent only until each input rode
    /// in `min_copies` datagrams.
    #[test]
    fn older_bundles_stop_once_their_inputs_have_enough_copies() {
        let mut h: InputHistory<Vec<u8>> = InputHistory::new(8);
        let budget = BUNDLE_HEADER_BYTES + 502; // one 500-byte input (+2 length bytes) per bundle
        let mut per_send = Vec::new();
        for t in 0..6u64 {
            h.push(t, vec![t as u8; 500]);
            let sent = h.bundles_for_send(budget, MAX_INPUT_BUNDLES_PER_SEND, 3);
            per_send.push(sent.iter().map(|b| b.first_tick).collect::<Vec<_>>());
        }
        // Each input rides in exactly 3 datagrams: as the newest, then twice as an older bundle.
        assert_eq!(per_send[0], vec![0]);
        assert_eq!(per_send[1], vec![1, 0]);
        assert_eq!(per_send[2], vec![2, 1, 0]);
        assert_eq!(per_send[3], vec![3, 2, 1]);
        assert_eq!(per_send[5], vec![5, 4, 3]);
    }

    /// A codec with its own delta: a repeated input costs one byte.
    #[derive(Debug, Clone, PartialEq)]
    struct DeltaPad(u64);
    impl NetCodec for DeltaPad {
        fn encode(&self, w: &mut WireWriter) {
            w.u64(self.0);
        }
        fn decode(r: &mut WireReader<'_>) -> Result<Self, WireError> {
            Ok(Self(r.u64()?))
        }
        fn encode_delta(&self, previous: &Self, w: &mut WireWriter) {
            if self == previous {
                w.u8(0);
            } else {
                w.u8(1);
                self.encode(w);
            }
        }
        fn decode_delta(previous: &Self, r: &mut WireReader<'_>) -> Result<Self, WireError> {
            match r.u8()? {
                0 => Ok(previous.clone()),
                _ => Self::decode(r),
            }
        }
    }

    #[test]
    fn bundles_code_each_input_against_the_one_before() {
        let bundle = InputBundle {
            first_tick: 7,
            inputs: vec![DeltaPad(1), DeltaPad(1), DeltaPad(1), DeltaPad(2)],
        };
        let mut w = WireWriter::new();
        bundle.encode(&mut w);
        let bytes = w.finish();
        assert_eq!(bytes.len(), BUNDLE_HEADER_BYTES + 8 + 1 + 1 + 9);
        let back = InputBundle::<DeltaPad>::decode(&mut WireReader::new(&bytes)).expect("valid");
        assert_eq!(back, bundle);
        // The default delta is the full value: a plain codec's bundle bytes are unchanged.
        let plain = InputBundle {
            first_tick: 7,
            inputs: vec![1u32, 1, 2],
        };
        let mut w = WireWriter::new();
        plain.encode(&mut w);
        let mut expected = WireWriter::new();
        expected.u64(7);
        expected.u8(3);
        for v in [1u32, 1, 2] {
            v.encode(&mut expected);
        }
        assert_eq!(w.finish(), expected.finish());
    }
}
