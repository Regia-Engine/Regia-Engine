// SPDX-License-Identifier: MPL-2.0
//! Lockstep start-from-save (spec 123 § 6, § 15 row 3, ADR-10403).
//!
//! Virtual time only. The reference run never stops. The loaded run starts at tick `N` from the
//! world the reference had there, with new occupant identities, and must hash the same at every
//! later tick.

use super::save::{self, AiPlacement, LockstepSaveParts, StartFromSave, StartOccupant};
use super::wire::{self, SeatStream};
use super::*;
use crate::match_save::{Identity, MatchSaveReader, MatchSeat, Occupant, SaveKind, SeatRecord, StateCheck};
use crate::payload::{NetCodec, NetGame};
use crate::session::TimeoutPolicy;
use crate::wire::{WireError, WireReader, WireWriter};

const N: u64 = 40;
const EXTRA: u64 = 1_200;
const DELAY: u16 = 2;
const T0: u64 = 1_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Word(u64);

impl NetCodec for Word {
    fn encode(&self, w: &mut WireWriter) {
        w.u64(self.0);
    }
    fn decode(r: &mut WireReader<'_>) -> Result<Self, WireError> {
        Ok(Self(r.u64()?))
    }
}

struct Game;
impl NetGame for Game {
    type Message = Vec<u8>;
    type Input = Word;
    type JoinData = ();
    const GAME_ID: &'static str = "regia.lockstep.save.test";
    const PROTOCOL_VERSION: u32 = 1;
}

fn long_timeout() -> TimeoutPolicy {
    TimeoutPolicy {
        timeout_ms: 3_600_000,
        interrupt_ms: 60_000,
        start_grace_ms: 600_000,
    }
}

fn pinned() -> LockstepConfig {
    LockstepConfig {
        initial_delay_ticks: DELAY,
        min_delay_ticks: DELAY,
        max_delay_ticks: DELAY,
        hash_every: 0,
        late_grace_ms: 0,
        timeout: long_timeout(),
        ..LockstepConfig::default()
    }
}

fn scripted(seat: u16, tick: u64) -> u64 {
    tick.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ u64::from(seat).wrapping_mul(0xBF58_476D_1CE4_E5B9)
}

fn sample(state: u64, seat: u16, tick: u64) -> u64 {
    state
        .wrapping_add(tick)
        .wrapping_mul(0x94D0_49BB_1331_11EB)
        .wrapping_add(u64::from(seat))
}

fn step_hash(state: u64, tick: u64, inputs: &[(u16, u64)]) -> u64 {
    let mut hash = state
        .wrapping_mul(0x1000_0000_01b3)
        .wrapping_add(tick)
        .wrapping_mul(0x1000_0000_01b3);
    for &(seat, word) in inputs {
        hash = hash
            .wrapping_mul(0x1000_0000_01b3)
            .wrapping_add(u64::from(seat))
            .wrapping_mul(0x1000_0000_01b3)
            .wrapping_add(word);
    }
    hash
}

fn state_of(world: &[u8]) -> u64 {
    let mut bytes = [0u8; 8];
    let n = world.len().min(8);
    bytes[..n].copy_from_slice(&world[..n]);
    u64::from_le_bytes(bytes)
}

#[derive(Clone, Copy)]
enum AiKind {
    /// Seats 2 and 3 play the script, through the host callback.
    Script,
    /// Seats 2 and 3 play the sample from the confirmed world, from tick `N` on.
    Sample,
}

fn input_word(kind: AiKind, state: u64, seat: u16, tick: u64) -> u64 {
    match kind {
        AiKind::Sample if seat >= 2 => sample(state, seat, tick),
        _ => scripted(seat, tick),
    }
}

fn row(kind: AiKind, state: u64, tick: u64, skip: Option<u16>) -> Vec<(u16, u64)> {
    (0..4u16)
        .filter(|seat| Some(*seat) != skip)
        .map(|seat| (seat, input_word(kind, state, seat, tick)))
        .collect()
}

/// State after tick `N`, then the hash after every tick `N + 1 ..= N + extra`.
fn reference(kind: AiKind, extra: u64) -> (u64, Vec<u64>) {
    let mut state = 0u64;
    for tick in 1..=N {
        state = step_hash(state, tick, &row(AiKind::Script, state, tick, None));
    }
    let at_n = state;
    let mut hashes = Vec::with_capacity(extra as usize);
    for tick in (N + 1)..=(N + extra) {
        state = step_hash(state, tick, &row(kind, state, tick, None));
        hashes.push(state);
    }
    (at_n, hashes)
}

fn occupants(ai_from: u16) -> Vec<StartOccupant> {
    (0..4u16)
        .map(|seat| StartOccupant {
            seat,
            ai: (seat >= ai_from).then_some(AiPlacement::HostInputs),
            // New humans: these hashes are not the ones stored in the save's seat table.
            name: format!("new-{seat}"),
            identity: [0xA0 + seat as u8; 16],
            profile: if seat >= ai_from {
                "script".to_owned()
            } else {
                String::new()
            },
        })
        .collect()
}

fn now_for(tick: u64) -> u64 {
    T0 + tick.saturating_sub(N + 1) * 17
}

fn fresh(role: HostRole, config: LockstepConfig) -> LockstepHost<Game> {
    LockstepHost::new(config, role)
}

fn arm_ai(host: &mut LockstepHost<Game>, kind: AiKind) {
    host.set_ai_inputs(move |seat, tick, world| Word(input_word(kind, state_of(world), seat.0, tick)));
}

fn start_at(host: &mut LockstepHost<Game>, at_n: u64, occs: Vec<StartOccupant>) -> [u8; 32] {
    let save_id = [0x11; 32];
    host.start_from_save(StartFromSave {
        save_id,
        tick: N,
        world: at_n.to_le_bytes().to_vec(),
        state_check: at_n,
        occupants: occs,
        role_patch: Vec::new(),
        now_ms: T0,
    })
    .expect("start");
    save_id
}

fn record_tag_of(occs: &[StartOccupant], world: &[u8]) -> u64 {
    let (_, tag, _) = save::encode_start_envelope(&[0x11; 32], N, DELAY, occs, &[], world).expect("envelope");
    tag
}

fn vote_remote(host: &mut LockstepHost<Game>, seat: SeatId, hash: u64, tag: u64) {
    let msg = wire::InputsMsg {
        seq: 1,
        ack_next: N + 1,
        catching_up: true,
        votes: vec![(N, hash)],
        first_tick: N + 1,
        ..wire::InputsMsg::default()
    };
    host.receive(seat, Lane::Datagram, &wire::encode_inputs(&msg), T0)
        .expect("vote datagram");
    let revote = wire::encode_seat_stream(&SeatStream::Revote {
        tick: N,
        round: save::START_RECORD_ROUND,
        hash: tag,
    });
    host.receive(seat, Lane::Stream, &revote, T0).expect("record tag");
}

fn countdown(host: &mut LockstepHost<Game>, seats: &[u16], kind: AiKind, state: u64) {
    for tick in (N + 1)..=(N + u64::from(DELAY)) {
        for &seat in seats {
            host.submit_countdown_input(SeatId(seat), tick, &Word(input_word(kind, state, seat, tick)))
                .expect("countdown");
        }
    }
}

fn present(frame: &LockstepFrame<Word>) -> Vec<(u16, u64)> {
    let mut inputs = Vec::new();
    for (seat, input) in &frame.inputs {
        match input {
            SeatInput::Present(Word(word)) => inputs.push((seat.0, *word)),
            other => panic!("seat {} tick {} input {other:?}", seat.0, frame.tick),
        }
    }
    inputs.sort();
    inputs
}

fn word_at(frame: &LockstepFrame<Word>, seat: u16) -> Option<u64> {
    frame.inputs.iter().find_map(|(id, input)| {
        if *id != SeatId(seat) {
            return None;
        }
        match input {
            SeatInput::Present(Word(word)) => Some(*word),
            _ => None,
        }
    })
}

fn fold_present(state: u64, frame: &LockstepFrame<Word>) -> u64 {
    step_hash(state, frame.tick, &present(frame))
}

/// Steps `extra` frames from a start that has already been voted open-ready (inputs for the
/// countdown are in the driver, votes are in). Returns the hash after each built frame.
fn step_loaded(
    host: &mut LockstepHost<Game>,
    kind: AiKind,
    humans: &[u16],
    mut state: u64,
    extra: u64,
) -> Vec<u64> {
    arm_ai(host, kind);
    host.note_confirmed_state(&state.to_le_bytes());
    let mut hashes = Vec::with_capacity(extra as usize);
    for offset in 0..extra {
        let tick = N + 1 + offset;
        if tick > N + u64::from(DELAY) {
            for &seat in humans {
                host.submit_tick_input(SeatId(seat), tick, &Word(input_word(kind, state, seat, tick)))
                    .expect("tick input");
            }
        }
        let frame = host
            .poll_frame(now_for(tick))
            .unwrap_or_else(|| panic!("frame {tick} did not build"));
        assert_eq!(frame.tick, tick);
        assert!(
            frame.membership.is_empty(),
            "tick {tick} membership {:?}",
            frame.membership
        );
        let got = present(&frame);
        let expect = row(kind, state, tick, None);
        assert_eq!(got, expect, "tick {tick}");
        state = fold_present(state, &frame);
        hashes.push(state);
        host.note_confirmed_state(&state.to_le_bytes());
    }
    hashes
}

fn open_script(extra_voters: &[u16]) -> (LockstepHost<Game>, u64) {
    let (at_n, _) = reference(AiKind::Script, 1);
    let occs = occupants(2);
    let mut host = fresh(HostRole::Listen(SeatId(0)), pinned());
    start_at(&mut host, at_n, occs.clone());
    assert!(host.poll_frame(T0).is_none(), "the gate holds the first frame");
    assert_eq!(host.status(T0).start_vote_state, "pending");
    assert_eq!(host.status(T0).start_tick, Some(N));
    countdown(&mut host, &[0, 1], AiKind::Script, at_n);
    host.vote_start(at_n);
    let tag = record_tag_of(&occs, &at_n.to_le_bytes());
    for &seat in extra_voters {
        vote_remote(&mut host, SeatId(seat), at_n, tag);
    }
    (host, at_n)
}

#[test]
fn a_lockstep_save_keeps_the_world_the_hash_and_drops_pending_on_start() {
    let (at_n, _) = reference(AiKind::Script, 1);
    let header = save::prepare_lockstep_header(N, 60, "regia.lockstep.save.test", "checkpoint");
    let old = Identity {
        kind: "account".to_owned(),
        id_hash: [0x01; 16],
    };
    let parts = LockstepSaveParts {
        header,
        world: at_n.to_le_bytes().to_vec(),
        world_hash: at_n,
        tick: N,
        delay: 9,
        seats: vec![SeatRecord {
            seat: MatchSeat(0),
            rules_seat: None,
            team: 0,
            roles: Vec::new(),
            occupant: Occupant::Human {
                identity: old,
                name: "previous".to_owned(),
            },
            stints: Vec::new(),
            closed: false,
        }],
        pending_frames: vec![(N + 1, vec![0xFF, 0xEE])],
        corroborated: true,
    };
    let bytes = save::write_lockstep_save(&parts).expect("save");
    let reader = MatchSaveReader::read_bytes(&bytes).expect("read");
    assert!(matches!(reader.header().kind, SaveKind::Lockstep { delay: 9 }));
    assert_eq!(reader.header().tick, N);
    assert_eq!(reader.header().state_check, StateCheck::WorldHash(at_n));
    assert_eq!(reader.world().expect("world").body, at_n.to_le_bytes());
    let pending = reader.pending().expect("pending").body.clone();
    assert_eq!(save::decode_pending(&pending), vec![(N + 1, vec![0xFF, 0xEE])]);
    let note = reader.game("lockstep").expect("note");
    assert!(save::read_lockstep_corroborated(&note.body));

    let quiet = LockstepSaveParts {
        corroborated: false,
        ..parts.clone()
    };
    let quiet_bytes = save::write_lockstep_save(&quiet).expect("quiet");
    let quiet_reader = MatchSaveReader::read_bytes(&quiet_bytes).expect("quiet read");
    let quiet_note = quiet_reader.game("lockstep").expect("note");
    assert!(!save::read_lockstep_corroborated(&quiet_note.body));
    assert!(!save::read_lockstep_corroborated(&[]));

    let (mut host, _) = open_script(&[1]);
    let hashes = step_loaded(&mut host, AiKind::Script, &[0, 1], at_n, 1);
    assert_eq!(hashes.len(), 1);
    assert_eq!(host.start_fault(), None);
    let status = host.status(now_for(N + 1));
    assert_eq!(status.start_vote_state, "agreed");
    assert!(status.start_votes >= 2, "votes {}", status.start_votes);
}

#[test]
fn the_start_record_rides_catch_up_and_the_countdown_is_not_a_gap() {
    let (at_n, expect) = reference(AiKind::Script, u64::from(DELAY) + 2);
    let occs = occupants(2);
    let mut host = fresh(HostRole::Listen(SeatId(0)), pinned());
    start_at(&mut host, at_n, occs);
    assert!(host.poll_frame(T0).is_none());
    let mut seat = LockstepSeat::<Game>::catching_up(pinned(), SeatId(1));
    let payloads = host.outgoing(T0);
    assert!(
        !payloads.is_empty(),
        "the catch-up leaves before any frame exists"
    );
    for (to, out) in payloads {
        assert_eq!(to, SeatId(1));
        seat.receive(out.lane, &out.bytes, T0).expect("catch-up");
    }
    assert!(seat.poll_event().is_some());
    while seat.poll_event().is_some() {}
    let taken = seat.take_start_record().expect("start record");
    assert_eq!(taken.tick, N);
    assert_eq!(taken.world, at_n.to_le_bytes());
    assert!(taken.role_patch.is_empty());
    assert_eq!(seat.countdown_through(), Some(N + u64::from(DELAY)));
    assert_ne!(taken.occupants[0].identity, [0x01; 16]);
    for tick in (N + 1)..=(N + u64::from(DELAY)) {
        seat.submit_countdown_input(tick, &Word(scripted(1, tick)))
            .expect("seat countdown");
    }
    seat.vote_start(at_n);
    for out in seat.outgoing(T0) {
        host.receive(SeatId(1), out.lane, &out.bytes, T0)
            .expect("seat reply");
    }
    host.vote_start(at_n);
    countdown(&mut host, &[0], AiKind::Script, at_n);
    let hashes = step_loaded(&mut host, AiKind::Script, &[0, 1], at_n, u64::from(DELAY) + 2);
    assert_eq!(hashes, expect);
}

#[test]
fn four_seats_match_the_reference_for_1200_ticks() {
    let (at_n, expect) = reference(AiKind::Script, EXTRA);
    let (mut host, _) = open_script(&[1]);
    let hashes = step_loaded(&mut host, AiKind::Script, &[0, 1], at_n, EXTRA);
    assert_eq!(hashes.len(), EXTRA as usize);
    assert_eq!(hashes, expect);
    eprintln!(
        "lockstep-save script first={:#x} last={:#x} ticks={}",
        hashes[0],
        hashes[hashes.len() - 1],
        hashes.len()
    );
}

#[test]
fn sample_ai_from_the_save_matches_in_both_runs() {
    let (at_n, expect) = reference(AiKind::Sample, EXTRA);
    let occs = occupants(2);
    let mut host = fresh(HostRole::Listen(SeatId(0)), pinned());
    start_at(&mut host, at_n, occs.clone());
    countdown(&mut host, &[0, 1], AiKind::Sample, at_n);
    host.vote_start(at_n);
    vote_remote(
        &mut host,
        SeatId(1),
        at_n,
        record_tag_of(&occs, &at_n.to_le_bytes()),
    );
    let hashes = step_loaded(&mut host, AiKind::Sample, &[0, 1], at_n, EXTRA);
    assert_eq!(hashes, expect);
    eprintln!(
        "lockstep-save sample first={:#x} last={:#x} ticks={}",
        hashes[0],
        hashes[hashes.len() - 1],
        hashes.len()
    );
}

#[test]
fn a_minority_seat_is_reloaded_and_the_match_still_matches() {
    let (at_n, expect) = reference(AiKind::Script, EXTRA);
    let occs = occupants(3);
    let mut host = fresh(HostRole::Listen(SeatId(0)), pinned());
    start_at(&mut host, at_n, occs.clone());
    assert!(host.poll_frame(T0).is_none());
    countdown(&mut host, &[0, 1, 2], AiKind::Script, at_n);
    host.vote_start(at_n);
    let tag = record_tag_of(&occs, &at_n.to_le_bytes());
    vote_remote(&mut host, SeatId(1), at_n, tag);
    vote_remote(&mut host, SeatId(2), at_n ^ 0xFFFF, tag);
    let hashes = step_loaded(&mut host, AiKind::Script, &[0, 1, 2], at_n, EXTRA);
    assert_eq!(hashes, expect);
    let mut reloaded = false;
    while let Some(event) = host.poll_event() {
        if let HostEvent::StartReload { seat, tick } = event {
            assert_eq!(seat, SeatId(2));
            assert_eq!(tick, N);
            reloaded = true;
        }
    }
    assert!(reloaded, "the minority seat is sent the start record again");
}

#[test]
fn a_host_in_the_minority_ends_with_match_save_state_mismatch() {
    let (at_n, _) = reference(AiKind::Script, 1);
    let occs = occupants(3);
    let mut host = fresh(HostRole::Listen(SeatId(0)), pinned());
    start_at(&mut host, at_n, occs.clone());
    host.vote_start(at_n ^ 1);
    let tag = record_tag_of(&occs, &at_n.to_le_bytes());
    vote_remote(&mut host, SeatId(1), at_n, tag);
    vote_remote(&mut host, SeatId(2), at_n, tag);
    assert!(host.poll_frame(T0).is_none());
    assert_eq!(host.start_fault(), Some("match_save_state_mismatch"));
    assert_eq!(host.status(T0).start_vote_state, "mismatch");
    assert!(host.poll_frame(now_for(N + 1)).is_none());
    let mut mismatch = false;
    while let Some(event) = host.poll_event() {
        if let HostEvent::StartMismatch { tick } = event {
            assert_eq!(tick, N);
            mismatch = true;
        }
    }
    assert!(mismatch);
}

#[test]
fn handing_an_ai_seat_to_a_human_stays_on_the_reference() {
    let k = N + 10;
    let (at_n, _) = reference(AiKind::Script, 1);
    let occs = occupants(1);
    let mut host = fresh(HostRole::Listen(SeatId(0)), pinned());
    start_at(&mut host, at_n, occs);
    countdown(&mut host, &[0], AiKind::Script, at_n);
    host.vote_start(at_n);
    arm_ai(&mut host, AiKind::Script);
    let token = host.resume_token(SeatId(1)).expect("ai token");
    let mut state = at_n;
    let mut handed = false;
    for offset in 0..30 {
        let tick = N + 1 + offset;
        if tick == k {
            let (leave, join) = host.hand_ai_seat_to_human(SeatId(1)).expect("handover");
            assert_eq!((leave, join), (k, k + 1));
            assert_eq!(
                host.resume(token, now_for(tick)),
                Err(LockstepError::ResumeRefused)
            );
            handed = true;
        }
        if tick > N + u64::from(DELAY) && host.members().any(|seat| seat == SeatId(0)) {
            host.submit_tick_input(SeatId(0), tick, &Word(scripted(0, tick)))
                .expect("local");
        }
        if tick > k {
            host.submit_tick_input(SeatId(1), tick, &Word(scripted(1, tick)))
                .expect("human");
        }
        for seat in [2u16, 3] {
            if tick > N + u64::from(DELAY) {
                host.submit_tick_input(SeatId(seat), tick, &Word(scripted(seat, tick)))
                    .expect("other ai via script when the callback also fills");
            }
        }
        host.note_confirmed_state(&state.to_le_bytes());
        let frame = host.poll_frame(now_for(tick)).expect("frame");
        assert_eq!(frame.tick, tick);
        if tick == k {
            assert!(
                frame
                    .membership
                    .iter()
                    .any(|change| { change.seat == SeatId(1) && change.kind == MembershipKind::Leave })
            );
            assert!(frame.inputs.iter().all(|(seat, _)| *seat != SeatId(1)));
        } else if tick == k + 1 {
            assert!(
                frame
                    .membership
                    .iter()
                    .any(|change| { change.seat == SeatId(1) && change.kind == MembershipKind::Join })
            );
        }
        let skip = (tick == k).then_some(1);
        let expect = row(AiKind::Script, state, tick, skip);
        assert_eq!(present(&frame), expect, "tick {tick}");
        state = fold_present(state, &frame);
    }
    assert!(handed);
}

#[test]
fn an_in_sim_command_is_one_tick_and_rollback_starts_from_a_save() {
    let (at_n, _) = reference(AiKind::Script, 1);
    let mut occs = occupants(2);
    occs[2].ai = Some(AiPlacement::InSim);
    occs[3].ai = Some(AiPlacement::InSim);
    let mut host = fresh(HostRole::Listen(SeatId(0)), pinned());
    start_at(&mut host, at_n, occs.clone());
    countdown(&mut host, &[0, 1], AiKind::Script, at_n);
    host.vote_start(at_n);
    vote_remote(
        &mut host,
        SeatId(1),
        at_n,
        record_tag_of(&occs, &at_n.to_le_bytes()),
    );
    let command = Word(0xC0FFEE);
    let at = N + 5;
    host.queue_in_sim_control(SeatId(2), at, &command.to_bytes().expect("bytes"))
        .expect("command");
    for offset in 0..8 {
        let tick = N + 1 + offset;
        if tick > N + u64::from(DELAY) {
            host.submit_tick_input(SeatId(0), tick, &Word(scripted(0, tick)))
                .expect("local");
            host.submit_tick_input(SeatId(1), tick, &Word(scripted(1, tick)))
                .expect("remote");
            host.submit_tick_input(SeatId(3), tick, &Word(scripted(3, tick)))
                .expect("in-sim sibling");
        }
        let frame = host.poll_frame(now_for(tick)).expect("frame");
        let word = word_at(&frame, 2);
        if tick == at {
            assert_eq!(word, Some(0xC0FFEE));
        } else if tick > N + u64::from(DELAY) {
            assert_eq!(word, None, "in-sim seat has no input at {tick}");
        }
    }

    let mut config = LockstepConfig::rollback(60);
    config.min_delay_ticks = DELAY;
    config.max_delay_ticks = DELAY;
    config.initial_delay_ticks = DELAY;
    config.hash_every = 0;
    config.late_grace_ms = 0;
    config.timeout = long_timeout();
    let (at_n, expect) = reference(AiKind::Script, 24);
    let occs = occupants(2);
    let mut host = fresh(HostRole::Listen(SeatId(0)), config);
    start_at(&mut host, at_n, occs.clone());
    assert!(host.poll_frame(T0).is_none(), "rollback holds until the vote");
    countdown(&mut host, &[0, 1], AiKind::Script, at_n);
    host.vote_start(at_n);
    vote_remote(
        &mut host,
        SeatId(1),
        at_n,
        record_tag_of(&occs, &at_n.to_le_bytes()),
    );
    let hashes = step_loaded(&mut host, AiKind::Script, &[0, 1], at_n, 24);
    assert_eq!(hashes, expect);
}

#[test]
fn an_in_process_ai_is_not_removed_for_silence() {
    let (at_n, _) = reference(AiKind::Script, 1);
    let mut config = pinned();
    config.timeout = TimeoutPolicy {
        timeout_ms: 1_000,
        interrupt_ms: 100,
        start_grace_ms: 0,
    };
    let occs = occupants(2);
    let mut host = fresh(HostRole::Listen(SeatId(0)), config);
    start_at(&mut host, at_n, occs.clone());
    countdown(&mut host, &[0, 1], AiKind::Script, at_n);
    host.vote_start(at_n);
    vote_remote(
        &mut host,
        SeatId(1),
        at_n,
        record_tag_of(&occs, &at_n.to_le_bytes()),
    );
    arm_ai(&mut host, AiKind::Script);
    assert!(host.poll_frame(T0).is_some(), "first frame");
    let frame = host.poll_frame(T0 + 10_000);
    let frame = frame.expect("later frame");
    assert!(
        frame
            .membership
            .iter()
            .any(|change| { change.seat == SeatId(1) && change.kind == MembershipKind::Leave })
    );
    assert!(frame.inputs.iter().any(|(seat, _)| *seat == SeatId(2)));
    assert!(frame.inputs.iter().any(|(seat, _)| *seat == SeatId(3)));
}

#[test]
fn an_observer_that_cannot_load_state_cannot_save() {
    let error = crate::lockstep_server::LockstepServerError::ObserverCannotSave;
    assert_eq!(error.code(), "lockstep_observer_cannot_save");
}

fn take_reloads(host: &mut LockstepHost<Game>) -> Vec<SeatId> {
    let mut out = Vec::new();
    while let Some(event) = host.poll_event() {
        if let HostEvent::StartReload { seat, .. } = event {
            out.push(seat);
        }
    }
    out
}

/// Spec 123 § 6.2 and spec 120 § 7.6: the start tally waits for every expected voter, the way
/// the checkpoint quorum does, and a seat whose world hash loses is reloaded. Opening on the
/// first strict majority drops a later vote (`on_inputs` files it on the ordinary quorum, and
/// no checkpoint is open at `T`).
#[test]
fn a_corrupt_vote_that_arrives_after_a_partial_majority_is_reloaded() {
    let (at_n, _) = reference(AiKind::Script, 1);
    let occs = occupants(3);
    let mut host = fresh(HostRole::Listen(SeatId(0)), pinned());
    start_at(&mut host, at_n, occs.clone());
    countdown(&mut host, &[0, 1, 2], AiKind::Script, at_n);
    host.vote_start(at_n);
    let tag = record_tag_of(&occs, &at_n.to_le_bytes());
    vote_remote(&mut host, SeatId(1), at_n, tag);
    // Host and seat 1 are two of the three voters. Seat 2 has not voted.
    let _ = host.poll_frame(now_for(N + 1));
    vote_remote(&mut host, SeatId(2), at_n ^ 0xFFFF, tag);
    let _ = host.poll_frame(now_for(N + 1));
    let reloaded = take_reloads(&mut host);
    assert!(
        reloaded.contains(&SeatId(2)),
        "seat 2 voted a bad world hash after the other two agreed and was not reloaded: {reloaded:?} state {}",
        host.status(T0).start_vote_state
    );
}

/// The record tag is the other half of the start vote (occupants and role patch). A seat in the
/// minority is reloaded, same as a bad world hash. The tag is not the world hash: a seat can
/// match `state_check` and still hold a different patch.
#[test]
fn a_minority_start_record_tag_reloads_the_seat() {
    let (at_n, _) = reference(AiKind::Script, 1);
    let occs = occupants(3);
    let mut host = fresh(HostRole::Listen(SeatId(0)), pinned());
    start_at(&mut host, at_n, occs.clone());
    countdown(&mut host, &[0, 1, 2], AiKind::Script, at_n);
    host.vote_start(at_n);
    let tag = record_tag_of(&occs, &at_n.to_le_bytes());
    vote_remote(&mut host, SeatId(1), at_n, tag);
    vote_remote(&mut host, SeatId(2), at_n, tag ^ 1);
    let _ = host.poll_frame(now_for(N + 1));
    let reloaded = take_reloads(&mut host);
    assert!(
        reloaded.contains(&SeatId(2)),
        "seat 2's start-record tag disagreed and was not reloaded: {reloaded:?} state {}",
        host.status(T0).start_vote_state
    );
}

/// Envelope version 2 is a start record this build cannot read. It must not come back from
/// `take_start_record` as world bytes (that path is for a catch-up that is not a start).
#[test]
fn an_unknown_start_envelope_version_is_not_a_world() {
    let (at_n, _) = reference(AiKind::Script, 1);
    let occs = occupants(2);
    let mut host = fresh(HostRole::Listen(SeatId(0)), pinned());
    start_at(&mut host, at_n, occs);
    let mut payloads = host.outgoing(T0);
    let mut patched = 0usize;
    for (_, out) in &mut payloads {
        let Some(pos) = out.bytes.windows(4).position(|window| window == b"RLSS") else {
            continue;
        };
        assert_eq!(&out.bytes[pos + 4..pos + 6], &[1, 0], "envelope version bytes");
        out.bytes[pos + 4] = 2;
        patched += 1;
    }
    assert!(patched >= 1, "the catch-up did not carry a start envelope");
    let mut seat = LockstepSeat::<Game>::catching_up(pinned(), SeatId(1));
    for (to, out) in &payloads {
        assert_eq!(*to, SeatId(1));
        seat.receive(out.lane, &out.bytes, T0).expect("catch-up");
    }
    let mut ready = false;
    while let Some(event) = seat.poll_event() {
        if let SeatEvent::StateReady { .. } = event {
            ready = true;
        }
    }
    assert!(ready, "the version-2 catch-up did not deliver its state");
    let taken = seat.take_start_record();
    assert!(
        taken.is_none(),
        "version 2 came back as world bytes {:?}",
        taken.as_ref().and_then(|row| row.world.get(..4))
    );
}

/// Placement bytes other than 0, 1 and 2 are not version 1. Mapping them to `InSim` makes a
/// newer record look like a different controller while the record tag still matches, because
/// the tag hashes the raw occupant bytes.
#[test]
fn an_unknown_placement_byte_is_not_in_sim() {
    let base = StartOccupant {
        seat: 2,
        ai: Some(AiPlacement::HostInputs),
        name: "a".to_owned(),
        identity: [0xA2; 16],
        profile: "script".to_owned(),
    };
    let mut other = base.clone();
    other.ai = Some(AiPlacement::InSim);
    let world = 7u64.to_le_bytes();
    let (host_inputs, _, _) =
        save::encode_start_envelope(&[0x11; 32], N, DELAY, &[base], &[], &world).expect("encode");
    let (in_sim, _, _) =
        save::encode_start_envelope(&[0x11; 32], N, DELAY, &[other], &[], &world).expect("encode");
    let diffs: Vec<usize> = host_inputs
        .iter()
        .zip(&in_sim)
        .enumerate()
        .filter(|(_, (left, right))| left != right)
        .map(|(index, _)| index)
        .collect();
    assert_eq!(diffs.len(), 1, "placement is one byte, diffs {diffs:?}");
    let mut bad = host_inputs;
    bad[diffs[0]] = 9;
    assert!(
        save::decode_start_taken(N, &bad).is_none(),
        "placement byte 9 decoded as a version-1 occupant"
    );
}

/// Two voters who disagree on the record tag are a tie. The start stays pending and neither
/// seat is reloaded (spec 123 § 6.2). A strict majority is what reloads a seat.
#[test]
fn a_two_voter_record_tag_tie_holds_the_start() {
    let (at_n, _) = reference(AiKind::Script, 1);
    let occs = occupants(2);
    let mut host = fresh(HostRole::Listen(SeatId(0)), pinned());
    start_at(&mut host, at_n, occs.clone());
    countdown(&mut host, &[0, 1], AiKind::Script, at_n);
    host.vote_start(at_n);
    let tag = record_tag_of(&occs, &at_n.to_le_bytes());
    vote_remote(&mut host, SeatId(1), at_n, tag ^ 1);
    assert!(
        host.poll_frame(now_for(N + 1)).is_none(),
        "a one-against-one record tag opened the start"
    );
    let reloaded = take_reloads(&mut host);
    assert!(
        reloaded.is_empty(),
        "a one-against-one record tag reloaded a seat: {reloaded:?}"
    );
    assert_eq!(host.status(T0).start_vote_state, "pending");
}

/// The world-hash half of a start vote and nothing else: no record tag on the stream.
fn vote_world_only(host: &mut LockstepHost<Game>, seat: SeatId, hash: u64) {
    let msg = wire::InputsMsg {
        seq: 1,
        ack_next: N + 1,
        catching_up: true,
        votes: vec![(N, hash)],
        first_tick: N + 1,
        ..wire::InputsMsg::default()
    };
    host.receive(seat, Lane::Datagram, &wire::encode_inputs(&msg), T0)
        .expect("vote datagram");
}

fn take_timeouts(host: &mut LockstepHost<Game>) -> Vec<(u64, Vec<SeatId>)> {
    let mut out = Vec::new();
    while let Some(event) = host.poll_event() {
        if let HostEvent::StartTimeout { tick, missing } = event {
            out.push((tick, missing));
        }
    }
    out
}

/// The start-vote window `pinned()` gets from `long_timeout()`: the larger of the loader grace
/// and the silence timeout.
fn vote_window() -> u64 {
    let policy = long_timeout();
    policy.start_grace_ms.max(policy.timeout_ms)
}

/// RF-025: a voter that never sends both halves (scripted here: seat 2 sends its world hash and
/// never its record tag) held the start `pending` forever. At the deadline the start is refused
/// with `match_save_start_vote_timeout`, naming the seat. One millisecond earlier it still waits.
#[test]
fn a_silent_start_voter_times_out_the_start() {
    let (at_n, _) = reference(AiKind::Script, 1);
    let occs = occupants(3);
    let mut host = fresh(HostRole::Listen(SeatId(0)), pinned());
    start_at(&mut host, at_n, occs.clone());
    countdown(&mut host, &[0, 1, 2], AiKind::Script, at_n);
    host.vote_start(at_n);
    let tag = record_tag_of(&occs, &at_n.to_le_bytes());
    vote_remote(&mut host, SeatId(1), at_n, tag);
    vote_world_only(&mut host, SeatId(2), at_n);
    let deadline = T0 + vote_window();
    assert!(
        host.poll_frame(deadline - 1).is_none(),
        "half a vote opened the start"
    );
    assert_eq!(host.start_fault(), None, "refused before the deadline");
    assert_eq!(host.status(deadline - 1).start_vote_state, "pending");
    assert!(take_timeouts(&mut host).is_empty());

    assert!(
        host.poll_frame(deadline).is_none(),
        "a timed-out start built a frame"
    );
    assert_eq!(host.start_fault(), Some("match_save_start_vote_timeout"));
    assert_eq!(host.status(deadline).start_vote_state, "timeout");
    assert_eq!(take_timeouts(&mut host), vec![(N, vec![SeatId(2)])]);

    // The missing half arriving late does not reopen a refused start.
    vote_remote(&mut host, SeatId(2), at_n, tag);
    assert!(
        host.poll_frame(deadline + 17).is_none(),
        "a late vote reopened the start"
    );
    assert_eq!(host.start_fault(), Some("match_save_start_vote_timeout"));
    assert!(
        take_timeouts(&mut host).is_empty(),
        "the timeout was reported twice"
    );
}

/// A seat that sends nothing at all is a missing voter too, and so is a listen host that never
/// called `vote_start`.
#[test]
fn a_start_with_no_votes_times_out_and_lists_every_missing_seat() {
    let (at_n, _) = reference(AiKind::Script, 1);
    let mut host = fresh(HostRole::Listen(SeatId(0)), pinned());
    start_at(&mut host, at_n, occupants(3));
    let deadline = T0 + vote_window();
    assert!(host.poll_frame(deadline).is_none());
    assert_eq!(host.start_fault(), Some("match_save_start_vote_timeout"));
    assert_eq!(
        take_timeouts(&mut host),
        vec![(N, vec![SeatId(0), SeatId(1), SeatId(2)])]
    );
}

/// Two voters tied on the record tag hold the start (see
/// `a_two_voter_record_tag_tie_holds_the_start`) until the deadline, then it is refused with no
/// missing seat.
#[test]
fn a_record_tag_tie_times_out_at_the_deadline() {
    let (at_n, _) = reference(AiKind::Script, 1);
    let occs = occupants(2);
    let mut host = fresh(HostRole::Listen(SeatId(0)), pinned());
    start_at(&mut host, at_n, occs.clone());
    countdown(&mut host, &[0, 1], AiKind::Script, at_n);
    host.vote_start(at_n);
    let tag = record_tag_of(&occs, &at_n.to_le_bytes());
    vote_remote(&mut host, SeatId(1), at_n, tag ^ 1);
    let deadline = T0 + vote_window();
    assert!(host.poll_frame(deadline - 1).is_none());
    assert_eq!(host.status(deadline - 1).start_vote_state, "pending");
    assert!(host.poll_frame(deadline).is_none());
    assert_eq!(host.start_fault(), Some("match_save_start_vote_timeout"));
    assert_eq!(take_timeouts(&mut host), vec![(N, Vec::new())]);
}

/// A reloaded seat loads the start record again before it re-votes, so the reload gives it a
/// full window from the reload, not what was left of the first one.
#[test]
fn a_reload_restarts_the_start_vote_deadline() {
    // Four voters: seat 3's world hash loses 3 to 1 and is reloaded. The record tags split
    // 2-1-1, so nothing opens on that tally and the start waits for seat 3's new vote.
    let (at_n, _) = reference(AiKind::Script, 1);
    let occs = occupants(4);
    let mut host = fresh(HostRole::Listen(SeatId(0)), pinned());
    start_at(&mut host, at_n, occs.clone());
    countdown(&mut host, &[0, 1, 2, 3], AiKind::Script, at_n);
    host.vote_start(at_n);
    let tag = record_tag_of(&occs, &at_n.to_le_bytes());
    vote_remote(&mut host, SeatId(1), at_n, tag);
    vote_remote(&mut host, SeatId(2), at_n, tag ^ 1);
    vote_remote(&mut host, SeatId(3), at_n ^ 0xFFFF, tag ^ 2);
    let reload_at = T0 + 1_000;
    assert!(host.poll_frame(reload_at).is_none());
    assert_eq!(
        take_reloads(&mut host),
        vec![SeatId(3)],
        "seat 3 was not reloaded"
    );
    // Seat 3 never votes again.
    let first_deadline = T0 + vote_window();
    assert!(host.poll_frame(first_deadline).is_none());
    assert_eq!(
        host.start_fault(),
        None,
        "the first window refused a reloaded seat"
    );
    assert_eq!(host.status(first_deadline).start_vote_state, "pending");
    let reload_deadline = reload_at + vote_window();
    assert!(host.poll_frame(reload_deadline - 1).is_none());
    assert_eq!(host.start_fault(), None);
    assert!(host.poll_frame(reload_deadline).is_none());
    assert_eq!(host.start_fault(), Some("match_save_start_vote_timeout"));
    assert_eq!(take_timeouts(&mut host), vec![(N, vec![SeatId(3)])]);
}

/// A start that agrees before the deadline is not refused when the clock later passes it.
#[test]
fn an_agreed_start_ignores_the_deadline() {
    let (at_n, _) = reference(AiKind::Script, 1);
    let occs = occupants(3);
    let mut host = fresh(HostRole::Listen(SeatId(0)), pinned());
    start_at(&mut host, at_n, occs.clone());
    countdown(&mut host, &[0, 1, 2], AiKind::Script, at_n);
    host.vote_start(at_n);
    let tag = record_tag_of(&occs, &at_n.to_le_bytes());
    vote_remote(&mut host, SeatId(1), at_n, tag);
    vote_remote(&mut host, SeatId(2), at_n, tag);
    let _ = host.poll_frame(now_for(N + 1));
    assert_eq!(host.status(T0).start_vote_state, "agreed");
    let _ = host.poll_frame(T0 + vote_window() + 1);
    assert_eq!(host.start_fault(), None);
    assert_eq!(host.status(T0).start_vote_state, "agreed");
    assert!(take_timeouts(&mut host).is_empty());
}
