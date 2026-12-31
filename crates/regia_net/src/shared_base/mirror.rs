// SPDX-License-Identifier: MPL-2.0
//! The receiver half of the shared base: the frames a seat applied, the state it steps for the next
//! packet, and the seat's own state after each packet.

use std::collections::VecDeque;

use super::{
    SharedBaseConfig, SharedBaseError, SharedBaseStep, SharedPacket, SharedStep, check_public, keep_predicted,
};
use crate::model::NetTick;
use crate::range_delta::{
    DeltaTarget, RangeKey, RangeSnapshot, RangeView, RangeWalk, TargetCursor, apply_range_delta,
};

/// One applied packet.
#[derive(Debug)]
struct MirrorFrame {
    tick: NetTick,
    /// The public state every seat holding this frame steps from.
    public: RangeSnapshot,
    /// Cached stepped public state: `chain_public` holds `public` stepped to `chain_tick`.
    /// When `chain_tick == tick`, `chain_public` is unused and `public` is read directly.
    chain_tick: NetTick,
    chain_public: RangeSnapshot,
    /// The private ranges this seat holds.
    private: RangeSnapshot,
}

impl MirrorFrame {
    fn chain_state(&self) -> (NetTick, &RangeSnapshot) {
        if self.chain_tick > self.tick {
            (self.chain_tick, &self.chain_public)
        } else {
            (self.tick, &self.public)
        }
    }
}

/// The receiver half of a [`super::SharedBase`]. For each packet the game steps [`Self::step_input`] to
/// the packet's tick, exactly as the server stepped it, and passes the result to [`Self::apply`].
#[derive(Debug)]
pub struct SharedBaseMirror {
    config: SharedBaseConfig,
    /// Oldest first.
    frames: VecDeque<MirrorFrame>,
    state: RangeSnapshot,
    base: RangeSnapshot,
    next: RangeSnapshot,
    view: RangeView,
    changed: Vec<RangeKey>,
    dropped: Vec<RangeKey>,
}

impl SharedBaseMirror {
    /// A mirror holding nothing. `config` must have the server's `private_from_kind`; its `history` and
    /// snapshot caps bound what this receiver keeps and accepts.
    pub fn new(config: SharedBaseConfig) -> Self {
        let empty = || RangeSnapshot::with_max_bytes(config.delta.max_snapshot_bytes);
        Self {
            config,
            frames: VecDeque::new(),
            state: empty(),
            base: empty(),
            next: empty(),
            view: RangeView::new(),
            changed: Vec::new(),
            dropped: Vec::new(),
        }
    }

    /// What to step before applying `packet`: `None` for a full snapshot. Refuses a packet not after the
    /// newest applied one and a packet whose base this receiver does not hold. The public state
    /// starts at the original anchor. Use [`Self::step_input_detail`] to continue a cached chain.
    pub fn step_input(&self, packet: &SharedPacket<'_>) -> Result<Option<SharedStep<'_>>, SharedBaseError> {
        self.check_tick(packet.tick)?;
        let Some(base_tick) = packet.base_tick else {
            return Ok(None);
        };
        let frame = self.frame(base_tick)?;
        Ok(Some(SharedStep {
            base_tick,
            ticks: packet.tick.0 - base_tick.0,
            public: &frame.public,
        }))
    }

    /// Detailed variant of [`Self::step_input`] that also exposes `from_tick` (the tick of the
    /// cached chain state in `public`) for tick-dependent step functions (ADR-17260).
    pub fn step_input_detail(
        &self,
        packet: &SharedPacket<'_>,
    ) -> Result<Option<SharedBaseStep<'_>>, SharedBaseError> {
        self.check_tick(packet.tick)?;
        let Some(base_tick) = packet.base_tick else {
            return Ok(None);
        };
        let frame = self.frame(base_tick)?;
        let (from_tick, public) = frame.chain_state();
        Ok(Some(SharedBaseStep {
            base_tick,
            from_tick,
            ticks: packet.tick.0.saturating_sub(from_tick.0),
            public,
            seat_count: 1,
        }))
    }

    /// Applies `packet` over `predicted` (the step of [`Self::step_input`]; `None` exactly for a full
    /// snapshot) and returns this seat's state at the packet's tick. A refused packet leaves the mirror
    /// unchanged. Acknowledge the packet's tick to the server after it applied.
    pub fn apply(
        &mut self,
        packet: &SharedPacket<'_>,
        predicted: Option<&RangeSnapshot>,
    ) -> Result<&RangeSnapshot, SharedBaseError> {
        self.check_tick(packet.tick)?;
        self.view.clear();
        self.base.clear();
        let mut applied_base_index = None;
        match (packet.base_tick, predicted) {
            (None, None) => {
                if !packet.carried.is_empty() {
                    return Err(SharedBaseError::CarriedWithoutBase);
                }
                apply_range_delta(None, packet.delta, &mut self.next)?;
            }
            (Some(base_tick), Some(predicted)) => {
                check_public(&self.config, predicted)?;
                let index = self.frame_index(base_tick)?;
                for (key, bytes) in predicted.iter() {
                    self.base.push(key, bytes)?;
                }
                for (key, bytes) in self.frames.get(index).iter().flat_map(|f| f.private.iter()) {
                    self.base.push(key, bytes)?;
                }
                for &key in packet.carried {
                    if self.config.is_private(key) {
                        return Err(SharedBaseError::PrivateKey { key });
                    }
                    keep_predicted(&mut self.view, predicted, key)?;
                }
                apply_range_delta(Some(&self.base), packet.delta, &mut self.next)?;
                applied_base_index = Some(index);
            }
            (Some(base_tick), None) => {
                return Err(SharedBaseError::PredictionMissing {
                    base_tick: base_tick.0,
                });
            }
            (None, Some(_)) => return Err(SharedBaseError::PredictionWithoutBase),
        }

        if let (Some(index), Some(predicted)) = (applied_base_index, predicted)
            && let Some(base_frame) = self.frames.get_mut(index)
        {
            base_frame.chain_tick = packet.tick;
            base_frame.chain_public.set_max_bytes(usize::MAX);
            base_frame.chain_public.copy_from_snapshot(predicted);
        }

        let mut frame = MirrorFrame {
            tick: packet.tick,
            public: RangeSnapshot::with_max_bytes(usize::MAX),
            chain_tick: packet.tick,
            chain_public: RangeSnapshot::with_max_bytes(usize::MAX),
            private: RangeSnapshot::with_max_bytes(usize::MAX),
        };
        let mut walk = TargetCursor::new(&self.next, DeltaTarget::View(&self.view));
        while let Some(range) = walk.next_range() {
            let half = if self.config.is_private(range.key) {
                &mut frame.private
            } else {
                &mut frame.public
            };
            half.push(range.key, range.bytes)?;
        }
        self.corrections(packet.base_tick.is_none());
        std::mem::swap(&mut self.state, &mut self.next);
        // The server's anchor never moves back, so nothing older than this packet's base is needed again.
        let keep_from = packet.base_tick.unwrap_or(NetTick(0));
        while self.frames.front().is_some_and(|f| f.tick < keep_from)
            || self.frames.len() >= self.config.history.max(1)
        {
            self.frames.pop_front();
        }
        self.frames.push_back(frame);
        Ok(&self.state)
    }

    /// This seat's state after the newest packet.
    pub fn state(&self) -> &RangeSnapshot {
        &self.state
    }

    /// The newest applied packet's tick.
    pub fn tick(&self) -> Option<NetTick> {
        self.frames.back().map(|f| f.tick)
    }

    /// The keys the newest packet inserted or changed against this seat's base, in key order. A range not
    /// listed was kept: it is either right as predicted or deferred by the server, so leave it alone in a
    /// world that has already moved on.
    pub fn changed(&self) -> &[RangeKey] {
        &self.changed
    }

    /// The keys the newest packet dropped, in key order.
    pub fn dropped(&self) -> &[RangeKey] {
        &self.dropped
    }

    /// Fills the change lists from the base and the new state.
    fn corrections(&mut self, full: bool) {
        self.changed.clear();
        self.dropped.clear();
        for index in 0..self.next.len() {
            let Some(now) = self.next.at(index) else { break };
            if self.base.find(now.key).is_none_or(|old| !old.same_bytes(&now)) {
                self.changed.push(now.key);
            }
        }
        for (key, _) in self.base.iter() {
            if self.next.index_of(key).is_none() {
                self.dropped.push(key);
            }
        }
        if full {
            // A full snapshot has no base: what it lacks of the state before it is gone.
            for (key, _) in self.state.iter() {
                if self.next.index_of(key).is_none() {
                    self.dropped.push(key);
                }
            }
        }
    }

    fn check_tick(&self, tick: NetTick) -> Result<(), SharedBaseError> {
        match self.tick() {
            Some(newest) if tick <= newest => Err(SharedBaseError::TickOrder {
                tick: tick.0,
                newest: newest.0,
            }),
            _ => Ok(()),
        }
    }

    fn frame_index(&self, tick: NetTick) -> Result<usize, SharedBaseError> {
        self.frames
            .binary_search_by_key(&tick, |f| f.tick)
            .map_err(|_| SharedBaseError::UnknownBase { base_tick: tick.0 })
    }

    fn frame(&self, tick: NetTick) -> Result<&MirrorFrame, SharedBaseError> {
        let index = self.frame_index(tick)?;
        self.frames
            .get(index)
            .ok_or(SharedBaseError::UnknownBase { base_tick: tick.0 })
    }
}
