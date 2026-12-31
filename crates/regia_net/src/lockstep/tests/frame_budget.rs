// SPDX-License-Identifier: MPL-2.0
//! The seat's frame budget (ADR-16198): a hostile frame authority cannot make a seat materialize
//! more frame bytes than the budget, and an honest match at its largest stays inside it.

use super::*;

/// The largest input the default config takes (`max_input_bytes`): 10 bytes of fields and a
/// length prefix, then the blob.
fn max_input(seat: u16, tick: u64) -> Vec<u8> {
    let pad = Pad {
        move_x: tick as i8,
        move_y: seat as i8,
        aim: tick as u32,
        buttons: seat,
        blob: (0..1_014u32)
            .map(|i| (i as u64 ^ tick ^ u64::from(seat)) as u8)
            .collect(),
    };
    let bytes = pad.to_bytes().expect("encodes");
    assert_eq!(bytes.len(), 1_024);
    bytes
}

fn joins(seats: std::ops::Range<u16>) -> Vec<MembershipChange> {
    seats
        .map(|seat| MembershipChange {
            seat: SeatId(seat),
            kind: MembershipKind::Join,
        })
        .collect()
}

fn frame(tick: u64, membership: Vec<MembershipChange>, entries: Vec<(SeatId, Option<Vec<u8>>)>) -> RawFrame {
    RawFrame {
        tick,
        delay_change: None,
        membership,
        control: Vec::new(),
        gap: false,
        entries,
        match_end: false,
    }
}

fn stream_payload(base_tick: u64, bodies: &[Vec<u8>]) -> Vec<u8> {
    wire::encode_stream_frames(base_tick, bodies.len(), bodies.iter().map(Vec::as_slice))
}

/// Encoded input bytes a frame hands the application.
fn input_bytes(frame: &LockstepFrame<Pad>) -> usize {
    frame
        .inputs
        .iter()
        .map(|(_, input)| match input {
            SeatInput::Present(pad) | SeatInput::Held(pad) => pad.to_bytes().map_or(0, |b| b.len()),
            SeatInput::Absent => 0,
        })
        .sum()
}

/// The frame budget at the default config, worked out by hand: 64 seats × (1,024 + 16) bytes ×
/// (2 × 600 + 2 × 256) frames.
const DEFAULT_BUDGET: usize = 64 * 1_040 * 1_712;

/// A frame authority lists every seat the wire allows, each with a 1,024-byte input, then sends
/// one stream payload of 256 frames in which every seat repeats its input: 512 bytes a frame on
/// the wire. Each repeat bit would decode to the full input.
fn hostile_payloads() -> (Vec<u8>, Vec<u8>, usize, FrameState) {
    let seats = wire::MAX_SEATS as u16;
    let per_frame = wire::MAX_MEMBERSHIP_PER_FRAME as u16;
    let mut enc = FrameState::new(LockstepConfig::default().initial_delay_ticks);
    let mut setup = Vec::new();
    for (tick, first) in (0..seats).step_by(per_frame as usize).enumerate() {
        let listed = first + per_frame;
        let entries = (0..listed).map(|s| (SeatId(s), Some(max_input(s, 0)))).collect();
        setup.push(wire::encode_frame_body(
            &frame(tick as u64, joins(first..listed), entries),
            &mut enc,
        ));
    }
    let base = setup.len() as u64;
    let after_setup = enc.clone();
    let mut hostile = Vec::new();
    for i in 0..wire::MAX_FRAMES_PER_PAYLOAD as u64 {
        let entries = (0..seats).map(|s| (SeatId(s), Some(max_input(s, 0)))).collect();
        hostile.push(wire::encode_frame_body(
            &frame(base + i, Vec::new(), entries),
            &mut enc,
        ));
    }
    assert!(hostile.iter().all(|b| b.len() <= 520), "about one bit per seat");
    (
        stream_payload(0, &setup),
        stream_payload(base, &hostile),
        setup.len(),
        after_setup,
    )
}

/// Bytes the hostile payload makes a seat at the default config materialize: under the budget
/// (before the budget, all 256 frames decoded to 4,096 full inputs each, 1 GiB of input bytes).
#[test]
fn a_repeat_bit_flood_materializes_no_more_than_the_budget() {
    let (setup, hostile, setup_frames, _) = hostile_payloads();
    let mut seat = LockstepSeat::<Game>::new(LockstepConfig::default(), SeatId(0));
    assert_eq!(seat.receive(Lane::Stream, &setup, 0), Ok(()));
    let mut stepped = 0;
    while seat.next_frame().is_some() {
        stepped += 1;
    }
    assert_eq!(stepped, setup_frames);
    let _ = seat.receive(Lane::Stream, &hostile, 0);
    let mut materialized = 0usize;
    while let Some(frame) = seat.next_frame() {
        materialized += input_bytes(&frame);
    }
    println!(
        "hostile payload of {} bytes materialized {materialized} input bytes",
        hostile.len()
    );
    assert!(
        materialized <= DEFAULT_BUDGET,
        "{materialized} input bytes materialized past the {DEFAULT_BUDGET}-byte budget"
    );
}

/// The hostile payload is refused whole with a typed malformation, the seat's frames stay under
/// the budget, and the chain continues from where it was.
#[test]
fn a_payload_past_the_frame_budget_is_refused_whole() {
    let config = LockstepConfig::default();
    assert_eq!(config.frame_budget_bytes(), DEFAULT_BUDGET);
    assert_eq!(DEFAULT_BUDGET, 113_950_720);
    let (setup, hostile, setup_frames, mut enc) = hostile_payloads();
    let mut seat = LockstepSeat::<Game>::new(config, SeatId(0));
    assert_eq!(seat.receive(Lane::Stream, &setup, 0), Ok(()));
    while seat.next_frame().is_some() {}
    let before = seat.status().frame_bytes;
    let refused = seat.receive(Lane::Stream, &hostile, 0);
    let Err(error) = refused else {
        panic!("the hostile payload was taken: {refused:?}");
    };
    assert!(matches!(error, LockstepError::FrameBudget { budget, .. } if budget == DEFAULT_BUDGET));
    assert!(error.is_malformation());
    assert_eq!(error.code(), "lockstep_frame_budget");
    // Nothing of it was applied.
    assert_eq!(seat.frames_waiting(), 0);
    let status = seat.status();
    assert_eq!(status.frame_bytes, before);
    assert_eq!(status.frame_budget_refusals, 1);
    assert_eq!(status.frame_budget_bytes, DEFAULT_BUDGET as u64);
    assert!(status.frame_bytes <= status.frame_budget_bytes);
    // The chain is where it was: the next honest frame is taken.
    let seats = wire::MAX_SEATS as u16;
    let next = setup_frames as u64;
    let entries = (0..seats).map(|s| (SeatId(s), None)).collect();
    let body = wire::encode_frame_body(&frame(next, Vec::new(), entries), &mut enc);
    assert_eq!(
        seat.receive(Lane::Stream, &stream_payload(next, &[body]), 0),
        Ok(())
    );
    assert_eq!(seat.frames_waiting(), 1);
}

/// An honest match at the default config's largest: 64 seats, every input 1,024 bytes and new
/// each tick, a full log of stepped frames, and a 256-frame payload landing on a queue one short
/// of full. Every payload is taken, and the count is exact.
#[test]
fn the_honest_maximum_fits_the_default_frame_budget() {
    let config = LockstepConfig::default();
    let seats = DEFAULT_FRAME_BUDGET_SEATS as u16;
    let log = config.frame_log_ticks as u64;
    let mut seat = LockstepSeat::<Game>::new(config.clone(), SeatId(0));
    let mut enc = FrameState::new(config.initial_delay_ticks);
    let mut body = |tick: u64| {
        let membership = if tick == 0 { joins(0..seats) } else { Vec::new() };
        let entries = (0..seats)
            .map(|s| (SeatId(s), Some(max_input(s, tick))))
            .collect();
        wire::encode_frame_body(&frame(tick, membership, entries), &mut enc)
    };
    let mut send = |seat: &mut LockstepSeat<Game>, from: u64, to: u64| {
        let mut tick = from;
        while tick < to {
            let end = to.min(tick + wire::MAX_FRAMES_PER_PAYLOAD as u64);
            let bodies: Vec<Vec<u8>> = (tick..end).map(&mut body).collect();
            assert_eq!(
                seat.receive(Lane::Stream, &stream_payload(tick, &bodies), 0),
                Ok(())
            );
            tick = end;
        }
    };
    // A full log of stepped frames.
    send(&mut seat, 0, log);
    let mut stepped = 0;
    while seat.next_frame().is_some() {
        stepped += 1;
    }
    assert_eq!(stepped, log);
    // A queue one short of full, then a whole payload on top.
    send(&mut seat, log, 2 * log - 1);
    let peak = 2 * log - 1 + wire::MAX_FRAMES_PER_PAYLOAD as u64;
    send(&mut seat, 2 * log - 1, peak);
    assert_eq!(seat.frames_waiting() as u64, peak - log);
    let frame_cost = u64::from(seats) * (1_024 + FRAME_ENTRY_OVERHEAD_BYTES as u64);
    let status = seat.status();
    assert_eq!(status.frame_budget_refusals, 0);
    // Every frame held (log and queue), plus the joins of tick 0 (still in the log).
    let joins_cost = u64::from(seats) * FRAME_ENTRY_OVERHEAD_BYTES as u64;
    assert_eq!(status.frame_bytes, peak * frame_cost + joins_cost);
    assert!(status.frame_bytes <= status.frame_budget_bytes);
    println!(
        "honest maximum: {} of {} budget bytes",
        status.frame_bytes, status.frame_budget_bytes
    );
    // Stepping the queue rolls the oldest frames out of the log.
    while seat.next_frame().is_some() {}
    assert_eq!(seat.status().frame_bytes, log * frame_cost);
}

/// The budget follows the config: sanitized seats, and a server sized for its `max_seats`.
#[test]
fn the_frame_budget_follows_the_config() {
    let config = LockstepConfig {
        frame_budget_seats: 0,
        ..LockstepConfig::default()
    }
    .sanitized();
    assert_eq!(config.frame_budget_seats, 1);
    let config = LockstepConfig {
        frame_budget_seats: u32::MAX,
        ..LockstepConfig::default()
    }
    .sanitized();
    assert_eq!(config.frame_budget_seats, wire::MAX_SEATS as u32);
    let settings = crate::lockstep_server::LockstepServerSettings {
        max_seats: 1_000,
        ..Default::default()
    };
    assert_eq!(settings.lockstep_config(60).frame_budget_seats, 1_000);
    let small = crate::lockstep_server::LockstepServerSettings {
        max_seats: 4,
        ..Default::default()
    };
    assert_eq!(
        small.lockstep_config(60).frame_budget_seats,
        DEFAULT_FRAME_BUDGET_SEATS
    );
}
