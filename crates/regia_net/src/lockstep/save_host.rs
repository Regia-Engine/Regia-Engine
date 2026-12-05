// SPDX-License-Identifier: MPL-2.0
//! `LockstepHost` methods for starting from a save. A child of `host` so it can reach the
//! host's fields (ADR-10403).

use super::super::quorum::Voter;
use super::super::save::{AiPlacement, StartFromSave, StartGate, encode_start_envelope};
use super::super::stamp::Stamper;
use super::super::wire::{self, SeatDelta};
use super::super::{Lane, LockstepError, Outgoing, SeatId};
use super::{Held, HostEvent, LockstepHost, peer};
use crate::payload::{NetCodec, NetGame};

impl<G: NetGame> LockstepHost<G> {
    /// Opens the match on a lockstep save at tick `T` (spec 123 § 6.2).
    ///
    /// Occupants are members before the first frame, so that frame does not re-join them. Remote
    /// humans receive the start record on the catch-up path with no frames after `T`. Frame
    /// `T + 1` is built only after every expected voter has sent a world hash and a record tag
    /// and those votes agree with the save. A seat in the minority on either is reloaded. The
    /// frame log starts at `T + 1`. Pending frames in the file are not replayed.
    ///
    /// The countdown is [`super::super::LockstepConfig::initial_delay_ticks`], not the delay
    /// stored in the save. Seats capture inputs for `T + 1 ..= T + delay` during the vote, via
    /// [`Self::submit_tick_input`] on the host and
    /// [`super::super::LockstepSeat::submit_countdown_input`] on a seat.
    pub fn start_from_save(&mut self, start: StartFromSave) -> Result<(), LockstepError> {
        if self.started() {
            return Err(LockstepError::Malformed("the lockstep host has already started"));
        }
        if self.ended_at.is_some() {
            return Err(LockstepError::MatchEnded);
        }
        if start.world.is_empty() {
            return Err(LockstepError::Malformed("a lockstep start needs world bytes"));
        }
        if start.world.len() > wire::MAX_STATE_BYTES {
            return Err(LockstepError::Malformed("state past the catch-up limit"));
        }
        let delay = self.config.initial_delay_ticks;
        let tick = start.tick;
        let next = tick.saturating_add(1);
        let (envelope, record_tag, _) = encode_start_envelope(
            &start.save_id,
            tick,
            delay,
            &start.occupants,
            &start.role_patch,
            &start.world,
        )?;
        self.state.delay = delay;
        self.state.delay_from = next;
        self.log_base.delay = delay;
        self.log_base.delay_from = next;
        self.state.seats.clear();
        self.log_base.seats.clear();
        self.members.clear();
        self.pending.clear();
        self.log.clear();
        for occ in &start.occupants {
            let seat = SeatId(occ.seat);
            self.new_occupant(seat);
            self.members.insert(seat);
            self.state.seats.insert(seat, SeatDelta::default());
            self.log_base.seats.insert(seat, SeatDelta::default());
            self.driver.add_peer(peer(seat));
            let mut row = super::HostSeat::new(next, self.tick_us);
            row.count_missing_from = next;
            row.admitted_ms = Some(start.now_ms);
            row.last_heard_ms = Some(start.now_ms);
            row.heard_any = true;
            if let Some(placement) = occ.ai {
                row.in_process = true;
                self.ai.insert(seat, placement);
            } else if self.role.local_seat() != Some(seat) {
                self.quorum.admit(Voter::Seat(seat));
            }
            self.seats.insert(seat, row);
        }
        self.origin_us = Some(start.now_ms.saturating_mul(1000));
        self.tick_base = next;
        self.next_tick = next;
        self.stamper = Stamper::resume_at(next, delay, next);
        self.open_capture = None;
        self.driver.resume_at(next);
        self.last_check_tick = next;
        let local = self.role.local_seat();
        let remotes: Vec<SeatId> = start
            .occupants
            .iter()
            .filter(|occ| occ.ai.is_none() && local != Some(SeatId(occ.seat)))
            .map(|occ| SeatId(occ.seat))
            .collect();
        for seat in remotes {
            self.catch_up(seat, tick, &envelope, start.now_ms)?;
        }
        self.start_tick = Some(tick);
        self.start_votes = 0;
        self.start_vote_state = "pending".to_owned();
        self.confirmed = start.world;
        self.start = Some(StartGate {
            tick,
            state_check: start.state_check,
            record_tag,
            save_id: start.save_id,
            role_patch: start.role_patch,
            envelope,
            countdown_through: tick.saturating_add(u64::from(delay)),
            world_votes: std::collections::BTreeMap::new(),
            record_votes: std::collections::BTreeMap::new(),
            open: false,
            failed: false,
            reloaded: std::collections::BTreeSet::new(),
            deadline_ms: start.now_ms.saturating_add(self.start_vote_window_ms()),
            timed_out: false,
        });
        Ok(())
    }

    /// How long a start vote may stay unagreed, milliseconds: the loader grace of
    /// [`super::super::LockstepConfig::timeout`] (a seat loads the start record before it votes),
    /// and never less than its silence timeout.
    fn start_vote_window_ms(&self) -> u64 {
        let policy = self.config.timeout;
        policy.start_grace_ms.max(policy.timeout_ms)
    }

    /// The host simulation's vote of the loaded world at the saved tick.
    ///
    /// A listen host votes as its seat. An observer votes as the observer. The record tag is
    /// filed with the same call. Frame `T + 1` stays unbuilt until the votes agree.
    pub fn vote_start(&mut self, world_hash: u64) {
        let votes = {
            let Some(gate) = self.start.as_mut() else {
                return;
            };
            if gate.open || gate.failed {
                return;
            }
            let tag = gate.record_tag;
            if let Some(voter) = self.role.voter() {
                gate.world_votes.insert(voter, world_hash);
                gate.record_votes.insert(voter, tag);
            }
            gate.world_votes.len() as u32
        };
        self.start_votes = votes;
    }

    /// Places `input` on `tick` for `seat`, as an input datagram for that tick would.
    ///
    /// During a start, seats call this for `T + 1 ..= T + delay` (the countdown) so those frames
    /// carry real inputs. Later ticks use it the same way when the game already sampled the tick.
    pub fn submit_tick_input(
        &mut self,
        seat: SeatId,
        tick: u64,
        input: &G::Input,
    ) -> Result<(), LockstepError> {
        if !self.started() {
            return Err(LockstepError::NotStarted);
        }
        if self.ended_at.is_some() {
            return Err(LockstepError::MatchEnded);
        }
        if !self.seats.contains_key(&seat) && !self.members.contains(&seat) {
            return Err(LockstepError::UnknownSeat(seat));
        }
        self.push_produced(seat, tick, input)
    }

    /// The countdown input for `seat` at `tick` (`T + 1 ..= T + delay`).
    pub fn submit_countdown_input(
        &mut self,
        seat: SeatId,
        tick: u64,
        input: &G::Input,
    ) -> Result<(), LockstepError> {
        let window = {
            let Some(gate) = self.start.as_ref() else {
                return Err(LockstepError::Malformed("the lockstep host has no start"));
            };
            (gate.tick, gate.countdown_through)
        };
        if tick <= window.0 || tick > window.1 {
            return Err(LockstepError::Malformed("tick outside the start countdown"));
        }
        self.submit_tick_input(seat, tick, input)
    }

    /// Game callback for [`AiPlacement::HostInputs`]. It reads the host's confirmed world bytes
    /// and returns that seat's input. The input is placed in the frame.
    pub fn set_ai_inputs<F>(&mut self, callback: F)
    where
        F: FnMut(SeatId, u64, &[u8]) -> G::Input + Send + 'static,
    {
        self.ai_fn = Some(Box::new(callback));
    }

    /// World bytes the AI callback reads. The game sets this from the confirmed simulation.
    pub fn note_confirmed_state(&mut self, bytes: &[u8]) {
        self.confirmed.clear();
        self.confirmed.extend_from_slice(bytes);
    }

    /// One [`AiPlacement::InSim`] command: the seat's input at `tick` and at no other tick.
    pub fn queue_in_sim_control(
        &mut self,
        seat: SeatId,
        tick: u64,
        command: &[u8],
    ) -> Result<(), LockstepError> {
        if !self.seats.contains_key(&seat) {
            return Err(LockstepError::UnknownSeat(seat));
        }
        if command.len() > self.config.max_input_bytes {
            return Err(LockstepError::InputTooLarge {
                len: command.len(),
                max: self.config.max_input_bytes,
            });
        }
        // Decode once so a command the game cannot step is refused before the frame.
        let _value = G::Input::from_bytes(command)?;
        self.ai.insert(seat, AiPlacement::InSim);
        if let Some(row) = self.seats.get_mut(&seat) {
            row.in_process = true;
        }
        self.in_sim.push((seat, tick, command.to_vec()));
        self.push_bytes(seat, tick, command)
    }

    /// Hands an AI seat to a human.
    ///
    /// The AI leaves on frame `K` (the next frame built) and the human joins on `K + 1`. The
    /// seat generation bumps, so the AI's resume token stops working. The human then catches up
    /// from the newest checkpoint with [`Self::catch_up`]; this call does not send that catch-up.
    ///
    /// Returns `(K, K + 1)`.
    pub fn hand_ai_seat_to_human(&mut self, seat: SeatId) -> Result<(u64, u64), LockstepError> {
        if !self.started() {
            return Err(LockstepError::NotStarted);
        }
        if self.start.as_ref().is_some_and(|gate| !gate.open || gate.failed) {
            return Err(LockstepError::Malformed("the start vote has not opened"));
        }
        let ai = self.ai.contains_key(&seat) || self.seats.get(&seat).is_some_and(|row| row.in_process);
        if !ai || !self.members.contains(&seat) {
            return Err(LockstepError::UnknownSeat(seat));
        }
        let leave = self.next_tick;
        let join = leave.saturating_add(1);
        self.new_occupant(seat);
        self.ai.remove(&seat);
        self.in_sim.retain(|(id, _, _)| *id != seat);
        self.remove_seat(seat);
        self.add_seat(seat);
        Ok((leave, join))
    }

    /// Why the start from a save was refused: `match_save_state_mismatch` when the host's loaded
    /// world lost the start vote, `match_save_start_vote_timeout` when the vote did not agree
    /// before its deadline (ADR-10613). `None` while the vote is pending or after it agreed.
    pub fn start_fault(&self) -> Option<&'static str> {
        self.start.as_ref().filter(|gate| gate.failed).map(|gate| {
            if gate.timed_out {
                "match_save_start_vote_timeout"
            } else {
                "match_save_state_mismatch"
            }
        })
    }

    pub(super) fn start_holds(&mut self, now_ms: u64) -> bool {
        if self.start.as_ref().is_some_and(|gate| gate.failed) {
            return true;
        }
        if self.start.as_ref().is_some_and(|gate| !gate.open) {
            self.tally_start(now_ms);
        }
        self.start.as_ref().is_some_and(|gate| !gate.open || gate.failed)
    }

    pub(super) fn fill_start_inputs(&mut self, tick: u64) {
        self.fill_in_sim(tick);
        let confirmed = self.confirmed.clone();
        let seats: Vec<SeatId> = self
            .ai
            .iter()
            .filter(|(_, placement)| **placement == AiPlacement::HostInputs)
            .map(|(seat, _)| *seat)
            .filter(|seat| !self.driver.has_input(peer(*seat), tick))
            .collect();
        if seats.is_empty() {
            return;
        }
        let Some(mut callback) = self.ai_fn.take() else {
            return;
        };
        let mut produced = Vec::with_capacity(seats.len());
        for seat in seats {
            produced.push((seat, callback(seat, tick, &confirmed)));
        }
        self.ai_fn = Some(callback);
        for (seat, input) in produced {
            if self.push_produced(seat, tick, &input).is_err() {
                self.rejected += 1;
            }
        }
    }

    pub(super) fn flush_start_payloads(&mut self, out: &mut Vec<(SeatId, Outgoing)>) {
        let local = self.role.local_seat();
        let mut queued = Vec::new();
        for (seat, row) in &mut self.seats {
            if Some(*seat) == local || row.in_process {
                row.stream_out.clear();
                row.orders.clear();
                continue;
            }
            for bytes in row.stream_out.drain(..) {
                queued.push((*seat, bytes));
            }
            for order in row.orders.drain(..) {
                queued.push((*seat, wire::encode_order(&order)));
            }
        }
        for (seat, bytes) in queued {
            self.stream_bytes_sent += bytes.len() as u64;
            out.push((
                seat,
                Outgoing {
                    lane: Lane::Stream,
                    bytes,
                },
            ));
        }
    }

    fn fill_in_sim(&mut self, tick: u64) {
        let due: Vec<(SeatId, Vec<u8>)> = self
            .in_sim
            .iter()
            .filter(|(_, at, _)| *at == tick)
            .map(|(seat, _, bytes)| (*seat, bytes.clone()))
            .collect();
        self.in_sim.retain(|(_, at, _)| *at != tick);
        for (seat, bytes) in due {
            if !self.driver.has_input(peer(seat), tick) && self.push_bytes(seat, tick, &bytes).is_err() {
                self.rejected += 1;
            }
        }
    }

    fn push_produced(&mut self, seat: SeatId, tick: u64, input: &G::Input) -> Result<(), LockstepError> {
        let bytes = input.to_bytes()?;
        if bytes.len() > self.config.max_input_bytes {
            return Err(LockstepError::InputTooLarge {
                len: bytes.len(),
                max: self.config.max_input_bytes,
            });
        }
        let value = G::Input::from_bytes(&bytes)?;
        self.driver.add_peer(peer(seat));
        if !self.driver.push_input(peer(seat), tick, Held { bytes, value }) {
            return Err(LockstepError::Malformed("input tick is outside the host buffer"));
        }
        Ok(())
    }

    fn push_bytes(&mut self, seat: SeatId, tick: u64, bytes: &[u8]) -> Result<(), LockstepError> {
        if bytes.len() > self.config.max_input_bytes {
            return Err(LockstepError::InputTooLarge {
                len: bytes.len(),
                max: self.config.max_input_bytes,
            });
        }
        let value = G::Input::from_bytes(bytes)?;
        self.driver.add_peer(peer(seat));
        if !self.driver.push_input(
            peer(seat),
            tick,
            Held {
                bytes: bytes.to_vec(),
                value,
            },
        ) {
            return Err(LockstepError::Malformed("input tick is outside the host buffer"));
        }
        Ok(())
    }

    fn expected_start_voters(&self) -> Vec<Voter> {
        let mut out = Vec::new();
        if let Some(voter) = self.role.voter() {
            out.push(voter);
        }
        let local = self.role.local_seat();
        for seat in &self.members {
            if Some(*seat) == local {
                continue;
            }
            if self.seats.get(seat).is_some_and(|row| row.in_process) {
                continue;
            }
            let voter = Voter::Seat(*seat);
            if !out.contains(&voter) {
                out.push(voter);
            }
        }
        out
    }

    /// Sends the start record again and drops that seat's vote, once.
    ///
    /// The old vote must not count after the reload: the seat loads the host's record and votes
    /// again. A seat already reloaded, or a catch-up that does not fit, is left as it is.
    fn reload_saved_seat(&mut self, seat: SeatId, tick: u64, envelope: &[u8], now_ms: u64) {
        if self
            .start
            .as_ref()
            .is_some_and(|gate| gate.reloaded.contains(&seat))
        {
            return;
        }
        if self.catch_up(seat, tick, envelope, now_ms).is_err() {
            return;
        }
        let window = self.start_vote_window_ms();
        if let Some(gate) = self.start.as_mut() {
            gate.reloaded.insert(seat);
            gate.world_votes.remove(&Voter::Seat(seat));
            gate.record_votes.remove(&Voter::Seat(seat));
            // The reloaded seat loads the record again before it votes: it gets a full window.
            gate.deadline_ms = gate.deadline_ms.max(now_ms.saturating_add(window));
        }
        self.events.push_back(HostEvent::StartReload { seat, tick });
    }

    fn tally_start(&mut self, now_ms: u64) {
        if self.start.as_ref().is_none_or(|gate| gate.open || gate.failed) {
            return;
        }
        let expected = self.expected_start_voters();
        let n = expected.len();
        if n == 0 {
            self.open_start();
            return;
        }
        struct Read {
            tick: u64,
            pending: bool,
            good_world: usize,
            world_majority: bool,
            record_majority: bool,
            wrong_majority: bool,
            wrong_record: bool,
            host_voted: bool,
            host_bad: bool,
            minorities: Vec<SeatId>,
            record_minorities: Vec<SeatId>,
            missing: Vec<SeatId>,
            deadline_ms: u64,
        }
        let host_voter = self.role.voter();
        let local = self.role.local_seat();
        let Some(read) = self.start.as_ref().map(|gate| {
            let state_check = gate.state_check;
            let record_tag = gate.record_tag;
            let mut world_counts: std::collections::BTreeMap<u64, usize> = std::collections::BTreeMap::new();
            let mut record_counts: std::collections::BTreeMap<u64, usize> = std::collections::BTreeMap::new();
            let mut good_world = 0usize;
            let mut good_record = 0usize;
            let mut pending = false;
            let mut minorities = Vec::new();
            let mut record_minorities = Vec::new();
            let mut missing = Vec::new();
            for voter in &expected {
                let world = gate.world_votes.get(voter);
                let record = gate.record_votes.get(voter);
                // Both halves are one vote (spec 123 § 6.2). A missing half is not a disagreement.
                if world.is_none() || record.is_none() {
                    pending = true;
                    if let Voter::Seat(seat) = voter {
                        missing.push(*seat);
                    }
                }
                if let Some(hash) = world {
                    *world_counts.entry(*hash).or_default() += 1;
                    if *hash == state_check {
                        good_world += 1;
                    } else if let Voter::Seat(seat) = voter
                        && local != Some(*seat)
                    {
                        minorities.push(*seat);
                    }
                }
                if let Some(tag) = record {
                    *record_counts.entry(*tag).or_default() += 1;
                    if *tag == record_tag {
                        good_record += 1;
                    } else if let Voter::Seat(seat) = voter
                        && local != Some(*seat)
                    {
                        record_minorities.push(*seat);
                    }
                }
            }
            let majority = |count: usize| count.saturating_mul(2) > n;
            Read {
                tick: gate.tick,
                pending,
                good_world,
                world_majority: majority(good_world),
                record_majority: majority(good_record),
                wrong_majority: world_counts
                    .iter()
                    .any(|(hash, count)| *hash != state_check && majority(*count)),
                wrong_record: record_counts
                    .iter()
                    .any(|(tag, count)| *tag != record_tag && majority(*count)),
                host_voted: host_voter.is_none_or(|voter| gate.world_votes.contains_key(&voter)),
                host_bad: host_voter.is_some_and(|voter| {
                    gate.world_votes
                        .get(&voter)
                        .is_some_and(|hash| *hash != state_check)
                }),
                minorities,
                record_minorities,
                missing,
                deadline_ms: gate.deadline_ms,
            }
        }) else {
            return;
        };
        // The checkpoint quorum waits until every expected voter has voted (ADR-8146). Opening on
        // the first strict majority drops a later vote at tick T: no checkpoint is open there, so
        // the ordinary quorum discards it and the seat is not reloaded (ADR-10483). No frame
        // exists yet, so there is no checkpoint deadline to abstain on; the start has its own
        // (ADR-10613): a voter that never sends both halves refuses the start at `deadline_ms`
        // instead of holding it forever. `start_votes` stays the count of world hashes received
        // until this tally runs.
        if read.pending {
            if now_ms >= read.deadline_ms {
                let mut missing = read.missing;
                missing.sort();
                self.time_out_start(read.tick, missing);
            }
            return;
        }
        self.start_votes = read.good_world as u32;
        if (read.host_bad && read.world_majority) || read.wrong_majority || read.wrong_record {
            self.fail_start(read.tick);
            return;
        }
        // A tag tie (one against one) is not a minority. Reload only under a strict majority of
        // the saved hash or the saved tag, the same rule as a world hash. The envelope is cloned
        // only when a seat is actually reloaded.
        let reload_world = read.world_majority && !read.minorities.is_empty();
        let reload_record = read.record_majority && !read.record_minorities.is_empty();
        if reload_world || reload_record {
            let Some(envelope) = self.start.as_ref().map(|gate| gate.envelope.clone()) else {
                return;
            };
            if reload_world {
                for seat in read.minorities {
                    self.reload_saved_seat(seat, read.tick, &envelope, now_ms);
                }
            }
            if reload_record {
                for seat in read.record_minorities {
                    self.reload_saved_seat(seat, read.tick, &envelope, now_ms);
                }
            }
        }
        if read.world_majority && read.record_majority && read.host_voted && !read.host_bad {
            self.open_start();
            return;
        }
        // Every voter was heard and nothing opened, failed or reloaded: a tie. Past the deadline
        // it is refused the same way. A reload above moved the deadline, so it never lands here.
        if self
            .start
            .as_ref()
            .is_some_and(|gate| !gate.open && !gate.failed && now_ms >= gate.deadline_ms)
        {
            self.time_out_start(read.tick, Vec::new());
        }
    }

    fn time_out_start(&mut self, tick: u64, missing: Vec<SeatId>) {
        if let Some(gate) = self.start.as_mut() {
            gate.failed = true;
            gate.timed_out = true;
        }
        self.start_vote_state = "timeout".to_owned();
        self.events.push_back(HostEvent::StartTimeout { tick, missing });
    }

    fn open_start(&mut self) {
        let ready = {
            let Some(gate) = self.start.as_mut() else {
                return;
            };
            if gate.open || gate.failed {
                return;
            }
            gate.open = true;
            (gate.tick, gate.save_id, gate.role_patch.clone())
        };
        let (tick, save_id, role_patch) = ready;
        self.start_vote_state = "agreed".to_owned();
        self.events.push_back(HostEvent::StartReady {
            tick,
            save_id,
            role_patch,
        });
    }

    fn fail_start(&mut self, tick: u64) {
        if let Some(gate) = self.start.as_mut() {
            gate.failed = true;
        }
        self.start_vote_state = "mismatch".to_owned();
        self.events.push_back(HostEvent::StartMismatch { tick });
    }
}
