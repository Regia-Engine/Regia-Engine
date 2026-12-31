// SPDX-License-Identifier: MPL-2.0
//! Seeded round-trip and mutation properties for every lockstep payload codec (`wire.rs`).
//!
//! Each property draws its values from a fixed-seed [`FuzzRng`], so a failure names the seed that
//! reproduces it. Two kinds of check run per codec:
//!
//! - **Round trip**: a value the encoder accepts decodes to the same value (and, for the frame
//!   chain, the encoder's and decoder's delta bases stay equal tick after tick).
//! - **Accepted bytes are stable**: mutated encodings must never panic, and any mutation the
//!   decoder accepts must encode again to bytes that decode to the same value, so a peer that
//!   re-sends what it read (a migrated host re-encoding its frame log) cannot drift.

use std::collections::BTreeMap;

use regia_core::fuzz::{FuzzRng, mutate_bytes};

use super::wire::{
    self, CatchupHead, ControlRecord, FrameState, FramesHeader, InputsMsg, MAX_CONTROL_KIND,
    MAX_CONTROL_RECORD_BYTES, MAX_CONTROL_RECORDS_PER_FRAME, MAX_ENGINE_SECTION_BYTES, MAX_ENGINE_SECTIONS,
    MAX_FRAMES_PER_PAYLOAD, MAX_INPUTS_PER_DATAGRAM, MAX_PROBE_ROWS, MAX_SUBSYSTEM_ROWS,
    MAX_VOTES_PER_DATAGRAM, Order, RawFrame, SeatDelta, SeatStream,
};
use super::{LockstepConfig, MembershipChange, MembershipKind, SeatId};
use crate::desync::{MAX_SUBSYSTEM_NAME_BYTES, MAX_SUBSYSTEMS, ProbeRows, SubsystemRow};
use crate::feedback::LinkFeedback;

/// The small input-length cap: mutations reach the "input past the limit" edges often, and it
/// equals the frame body's byte-mask limit, so the mask form is used for every input that fits.
const SMALL_INPUT: usize = 64;
/// Seeds per property.
const SEEDS: u64 = 96;
/// Mutations per encoded sample.
const MUTATIONS: usize = 24;

/// The input-length cap a seed's samples are drawn and decoded under: even seeds take
/// [`SMALL_INPUT`], odd seeds the config default, whose inputs past 64 bytes take the full form.
fn input_cap(seed: u64) -> usize {
    if seed.is_multiple_of(2) {
        SMALL_INPUT
    } else {
        LockstepConfig::default().max_input_bytes
    }
}

/// A count or length in `0..=usual` most of the time and in `0..=limit` one time in four, so
/// samples stay quick while the decoders' own caps are reached.
fn up_to(rng: &mut FuzzRng, usual: usize, limit: usize) -> usize {
    if rng.chance(4) {
        rng.below(limit + 1)
    } else {
        rng.below(usual.min(limit) + 1)
    }
}

/// A seat id: mostly from a dozen, so joins and leaves meet seats already listed, and one time in
/// four anywhere in the `u16` range, so multi-byte varint ids and the largest id are encoded.
fn seat_id(rng: &mut FuzzRng) -> SeatId {
    if rng.chance(4) {
        SeatId(rng.next_u64() as u16)
    } else {
        SeatId(rng.below(12) as u16)
    }
}

fn control_record(rng: &mut FuzzRng) -> ControlRecord {
    let len = rng.below(MAX_CONTROL_RECORD_BYTES + 1);
    ControlRecord {
        kind: rng.range(1, MAX_CONTROL_KIND as usize) as u64,
        bytes: (0..len).map(|_| rng.byte()).collect(),
    }
}

/// A small pool of inputs, so the chain hits every entry form: same, mask, full and absent.
fn input_from_pool(rng: &mut FuzzRng, pool: &[Vec<u8>], cap: usize) -> Vec<u8> {
    if rng.chance(4) {
        let len = rng.below(cap + 1);
        return (0..len).map(|_| rng.byte()).collect();
    }
    let mut bytes = pool[rng.below(pool.len())].clone();
    // A one-byte change keeps the length, which is what selects the byte-mask form.
    if !bytes.is_empty() && rng.chance(2) {
        let at = rng.below(bytes.len());
        bytes[at] = rng.byte();
    }
    bytes
}

/// The next frame of a random chain, valid against the encoder's base `state`.
fn next_frame(
    rng: &mut FuzzRng,
    tick: u64,
    state: &FrameState,
    pool: &[Vec<u8>],
    cap: usize,
    last: bool,
) -> RawFrame {
    let delay_change = rng.chance(8).then(|| {
        let from = (tick + 1).max(state.delay_from) + rng.below(5) as u64;
        (rng.below(40) as u16, from)
    });
    let mut members: Vec<SeatId> = state.seats.keys().copied().collect();
    let mut membership = Vec::new();
    for _ in 0..rng.below(3) {
        let seat = seat_id(rng);
        let kind = if members.contains(&seat) && rng.chance(2) {
            members.retain(|s| *s != seat);
            MembershipKind::Leave
        } else {
            if !members.contains(&seat) {
                members.push(seat);
            }
            MembershipKind::Join
        };
        membership.push(MembershipChange { seat, kind });
    }
    members.sort_unstable();
    let control = if rng.chance(5) {
        (0..rng.range(1, MAX_CONTROL_RECORDS_PER_FRAME))
            .map(|_| control_record(rng))
            .collect()
    } else {
        Vec::new()
    };
    let gap = rng.chance(10);
    let entries = if gap {
        Vec::new()
    } else {
        members
            .iter()
            .map(|seat| (*seat, (!rng.chance(5)).then(|| input_from_pool(rng, pool, cap))))
            .collect()
    };
    RawFrame {
        tick,
        delay_change,
        membership,
        control,
        gap,
        entries,
        match_end: last && rng.chance(2),
    }
}

fn frame_state(rng: &mut FuzzRng, cap: usize) -> FrameState {
    let mut seats = BTreeMap::new();
    for _ in 0..rng.below(20) {
        let len = rng.below(cap + 1);
        seats.insert(
            SeatId(rng.next_u64() as u16),
            SeatDelta {
                present: rng.chance(2),
                bytes: (0..len).map(|_| rng.byte()).collect(),
                seen: rng.chance(2),
            },
        );
    }
    FrameState {
        seats,
        delay: rng.next_u64() as u16,
        delay_from: rng.next_u64() >> rng.below(64),
    }
}

/// A `u64` spread over every varint length, never `u64::MAX` (the `+ 1` fields wrap it).
fn wide_u64(rng: &mut FuzzRng) -> u64 {
    (rng.next_u64() >> rng.below(64)).min(u64::MAX - 1)
}

fn feedback(rng: &mut FuzzRng) -> Option<LinkFeedback> {
    rng.chance(2).then(|| LinkFeedback {
        server_tick: rng.below(1 << 20) as u64,
        newest_contiguous_tick: rng.chance(2).then(|| rng.below(1 << 20) as u64),
        margin_p50: rng.range(0, 64) as i32 - 32,
        margin_p5: rng.range(0, 64) as i32 - 32,
        margin_p5_tick: rng.chance(2).then(|| rng.below(1 << 20) as u64),
        margin_samples: rng.below(1000) as u32,
        inputs_late: rng.below(1000) as u64,
        inputs_missing: rng.below(1000) as u64,
        inputs_too_far_ahead: rng.below(1000) as u64,
        upstream_loss: 0.0,
        input_buffer_ticks: rng.range(1, 64) as u32,
    })
}

fn bodies(rng: &mut FuzzRng) -> Vec<Vec<u8>> {
    (0..up_to(rng, 40, MAX_FRAMES_PER_PAYLOAD))
        .map(|_| (0..rng.below(300)).map(|_| rng.byte()).collect())
        .collect()
}

fn inputs_msg(rng: &mut FuzzRng, cap: usize) -> InputsMsg {
    let pool: Vec<Vec<u8>> = (0..3)
        .map(|_| (0..rng.below(cap + 1)).map(|_| rng.byte()).collect())
        .collect();
    InputsMsg {
        seq: wide_u64(rng),
        ack_next: wide_u64(rng),
        down_p99_run: rng.next_u64() as u32,
        down_window_run: rng.next_u64() as u32,
        lead: rng.next_u64() as u16,
        hole: rng.chance(2),
        leave: rng.chance(2),
        catching_up: rng.chance(2),
        votes: (0..rng.below(MAX_VOTES_PER_DATAGRAM + 1))
            .map(|_| (wide_u64(rng), rng.next_u64()))
            .collect(),
        first_tick: wide_u64(rng) >> 1,
        inputs: (0..rng.below(MAX_INPUTS_PER_DATAGRAM + 1))
            .map(|_| (!rng.chance(4)).then(|| pool[rng.below(pool.len())].clone()))
            .collect(),
    }
}

fn voter(rng: &mut FuzzRng) -> Option<SeatId> {
    rng.chance(3).then(|| SeatId(rng.next_u64() as u16))
}

fn order(rng: &mut FuzzRng) -> Order {
    let from = wide_u64(rng) >> 1;
    match rng.below(7) {
        0 => Order::Recheck {
            tick: wide_u64(rng),
            from: rng.chance(2).then_some(from),
        },
        1 => Order::Resync {
            tick: wide_u64(rng),
            source: voter(rng),
        },
        2 => Order::ProvideState {
            tick: wide_u64(rng),
            target: voter(rng),
        },
        3 => Order::Probe {
            from,
            to: from + rng.below(MAX_PROBE_ROWS) as u64,
        },
        4 => Order::Removed { tick: wide_u64(rng) },
        5 => Order::Unresolved { tick: wide_u64(rng) },
        _ => Order::ProbeSubsystems {
            from,
            to: from + rng.below(MAX_SUBSYSTEM_ROWS) as u64,
        },
    }
}

fn seat_stream(rng: &mut FuzzRng) -> SeatStream {
    match rng.below(4) {
        0 => SeatStream::Revote {
            tick: wide_u64(rng),
            round: rng.range(1, 2) as u8,
            hash: rng.next_u64(),
        },
        1 => SeatStream::ProbeRows {
            from: wide_u64(rng),
            hashes: (0..up_to(rng, 64, MAX_PROBE_ROWS))
                .map(|_| rng.next_u64())
                .collect(),
        },
        2 => {
            let mut names: Vec<String> = Vec::new();
            for i in 0..rng.below(MAX_SUBSYSTEMS + 1) {
                let len = rng.below(MAX_SUBSYSTEM_NAME_BYTES.saturating_sub(4));
                let stem: String = (0..len).map(|_| char::from(b'a' + rng.below(26) as u8)).collect();
                // The index suffix keeps every name distinct, which the decoder requires.
                names.push(format!("{stem}{i}"));
            }
            let mut tick = rng.below(1000) as u64;
            let rows = (0..rng.below(MAX_SUBSYSTEM_ROWS + 1))
                .map(|_| {
                    tick += 1 + rng.below(4) as u64;
                    SubsystemRow {
                        tick,
                        world: rng.next_u64(),
                        hashes: names.iter().map(|_| rng.next_u64()).collect(),
                    }
                })
                .collect();
            SeatStream::SubsystemRows(ProbeRows { names, rows })
        }
        _ => SeatStream::PauseCtl(control_record(rng)),
    }
}

fn catchup(rng: &mut FuzzRng, cap: usize) -> CatchupHead {
    CatchupHead {
        state_tick: wide_u64(rng),
        base: frame_state(rng, cap),
        state_len: rng.below(wire::MAX_STATE_BYTES + 1),
        engine_len: rng.below(MAX_ENGINE_SECTION_BYTES + 1),
    }
}

/// Engine sections whose encoding stays within [`MAX_ENGINE_SECTION_BYTES`] (the encoder would cut
/// the rest), coming within a few header bytes of it when every section takes its full share. A
/// section's header is a one-byte kind and a varint length of at most three bytes.
fn engine_sections(rng: &mut FuzzRng) -> Vec<ControlRecord> {
    (0..rng.below(MAX_ENGINE_SECTIONS + 1))
        .map(|_| {
            let len = up_to(rng, 600, MAX_ENGINE_SECTION_BYTES / MAX_ENGINE_SECTIONS - 4);
            ControlRecord {
                kind: rng.range(1, MAX_CONTROL_KIND as usize) as u64,
                bytes: (0..len).map(|_| rng.byte()).collect(),
            }
        })
        .collect()
}

/// Mutates `bytes` and runs `check` on each mutation; `check` panics on a broken property.
fn for_mutations(bytes: &[u8], rng: &mut FuzzRng, mut check: impl FnMut(&[u8])) {
    for _ in 0..MUTATIONS {
        check(&mutate_bytes(bytes, rng));
    }
}

#[test]
fn frame_chain_round_trips_and_keeps_both_bases_equal() {
    for seed in 0..SEEDS {
        let mut rng = FuzzRng::new(seed);
        let cap = input_cap(seed);
        let pool: Vec<Vec<u8>> = (0..4)
            .map(|_| (0..rng.below(cap + 1)).map(|_| rng.byte()).collect())
            .collect();
        let mut enc = FrameState::new(4);
        let mut dec = FrameState::new(4);
        let first = rng.below(1000) as u64;
        let ticks = 48;
        let mut chain = Vec::new();
        for tick in first..first + ticks {
            let frame = next_frame(&mut rng, tick, &enc, &pool, cap, tick + 1 == first + ticks);
            let before = dec.clone();
            let body = wire::encode_frame_body(&frame, &mut enc);
            let got = wire::decode_frame_body(&body, tick, &mut dec, cap)
                .unwrap_or_else(|e| panic!("seed {seed} tick {tick}: {e}"));
            assert_eq!(got, frame, "seed {seed} tick {tick}: the decoded frame");
            assert_eq!(dec, enc, "seed {seed} tick {tick}: the delta bases");
            chain.push((tick, before, body));
        }
        // Accepted mutations of each body re-encode against the same base to a body that decodes
        // to the same frame and moves the base the same way.
        for (tick, before, body) in &chain {
            for_mutations(body, &mut rng, |bytes| {
                let mut a = before.clone();
                let Ok(frame) = wire::decode_frame_body(bytes, *tick, &mut a, cap) else {
                    return;
                };
                let mut e = before.clone();
                let again = wire::encode_frame_body(&frame, &mut e);
                let mut b = before.clone();
                let back = wire::decode_frame_body(&again, *tick, &mut b, cap)
                    .unwrap_or_else(|err| panic!("seed {seed} tick {tick}: re-encoded body: {err}"));
                assert_eq!(back, frame, "seed {seed} tick {tick}: re-encoded frame");
                assert_eq!(b, a, "seed {seed} tick {tick}: re-encoded base");
                assert_eq!(e, a, "seed {seed} tick {tick}: encoder base");
            });
        }
        // The same bodies travel in frames datagrams and stream payloads.
        let base_tick = chain[0].0;
        let raw: Vec<&[u8]> = chain.iter().map(|(_, _, b)| b.as_slice()).collect();
        let stream = wire::encode_stream_frames(base_tick, raw.len(), raw.iter().copied());
        let (tick, got) = wire::decode_stream_frames(&stream).unwrap_or_else(|e| panic!("seed {seed}: {e}"));
        assert_eq!(
            (tick, got),
            (base_tick, raw.clone()),
            "seed {seed}: stream frames"
        );
    }
}

#[test]
fn frames_datagram_round_trips_and_header_len_bounds_it() {
    for seed in 0..SEEDS {
        let mut rng = FuzzRng::new(seed ^ 0x0F0F);
        let bodies = bodies(&mut rng);
        let header = FramesHeader {
            seq: wide_u64(&mut rng),
            next_build: wide_u64(&mut rng),
            vote_ack: rng.chance(2).then(|| wide_u64(&mut rng) >> 1),
            base_tick: wide_u64(&mut rng) >> 1,
            feedback: feedback(&mut rng),
        };
        let bytes = wire::encode_frames_datagram(&header, bodies.len(), bodies.iter().map(Vec::as_slice));
        let (got, got_bodies) =
            wire::decode_frames_datagram(&bytes).unwrap_or_else(|e| panic!("seed {seed}: {e}"));
        assert_eq!(got, header, "seed {seed}: header");
        assert_eq!(
            got_bodies,
            bodies.iter().map(Vec::as_slice).collect::<Vec<_>>(),
            "seed {seed}: bodies"
        );
        // The packer sizes datagrams with `frames_header_len` + `body_cost`: an upper bound, never
        // more than one byte over (the count takes one byte under 128 frames).
        let sized =
            wire::frames_header_len(&header) + bodies.iter().map(|b| wire::body_cost(b)).sum::<usize>();
        assert!(
            bytes.len() <= sized && sized <= bytes.len() + 1,
            "seed {seed}: {} vs {sized}",
            bytes.len()
        );
        for_mutations(&bytes, &mut rng, |m| {
            let Ok((h, b)) = wire::decode_frames_datagram(m) else {
                return;
            };
            let again = wire::encode_frames_datagram(&h, b.len(), b.iter().copied());
            let (h2, b2) =
                wire::decode_frames_datagram(&again).unwrap_or_else(|e| panic!("seed {seed}: {e}"));
            assert_eq!((h2, b2), (h, b), "seed {seed}: re-encoded datagram");
        });
    }
}

#[test]
fn stream_frames_mutations_are_stable() {
    for seed in 0..SEEDS {
        let mut rng = FuzzRng::new(seed ^ 0x5157);
        let bodies = bodies(&mut rng);
        let base = wide_u64(&mut rng) >> 1;
        let bytes = wire::encode_stream_frames(base, bodies.len(), bodies.iter().map(Vec::as_slice));
        for_mutations(&bytes, &mut rng, |m| {
            let Ok((t, b)) = wire::decode_stream_frames(m) else {
                return;
            };
            let again = wire::encode_stream_frames(t, b.len(), b.iter().copied());
            assert_eq!(wire::decode_stream_frames(&again), Ok((t, b)), "seed {seed}");
        });
    }
}

#[test]
fn inputs_round_trip() {
    for seed in 0..SEEDS {
        let mut rng = FuzzRng::new(seed ^ 0x1A1A);
        let cap = input_cap(seed);
        let msg = inputs_msg(&mut rng, cap);
        let bytes = wire::encode_inputs(&msg);
        assert_eq!(wire::decode_inputs(&bytes, cap), Ok(msg), "seed {seed}");
        for_mutations(&bytes, &mut rng, |m| {
            let Ok(got) = wire::decode_inputs(m, cap) else {
                return;
            };
            let again = wire::encode_inputs(&got);
            assert_eq!(
                wire::decode_inputs(&again, cap),
                Ok(got),
                "seed {seed}: re-encoded"
            );
        });
    }
}

#[test]
fn orders_round_trip() {
    for seed in 0..SEEDS * 4 {
        let mut rng = FuzzRng::new(seed ^ 0x0DE5);
        let value = order(&mut rng);
        let bytes = wire::encode_order(&value);
        assert_eq!(wire::decode_order(&bytes), Ok(value), "seed {seed}");
        for_mutations(&bytes, &mut rng, |m| {
            let Ok(got) = wire::decode_order(m) else {
                return;
            };
            assert_eq!(
                wire::decode_order(&wire::encode_order(&got)),
                Ok(got),
                "seed {seed}: re-encoded"
            );
        });
    }
}

#[test]
fn seat_stream_round_trips() {
    for seed in 0..SEEDS * 2 {
        let mut rng = FuzzRng::new(seed ^ 0x5EA7);
        let value = seat_stream(&mut rng);
        let bytes = wire::encode_seat_stream(&value);
        assert_eq!(wire::decode_seat_stream(&bytes), Ok(value), "seed {seed}");
        for_mutations(&bytes, &mut rng, |m| {
            let Ok(got) = wire::decode_seat_stream(m) else {
                return;
            };
            let again = wire::encode_seat_stream(&got);
            assert_eq!(
                wire::decode_seat_stream(&again),
                Ok(got),
                "seed {seed}: re-encoded"
            );
        });
    }
}

#[test]
fn catchup_heads_round_trip() {
    for seed in 0..SEEDS {
        let mut rng = FuzzRng::new(seed ^ 0xCA7C);
        let cap = input_cap(seed);
        let head = catchup(&mut rng, cap);
        let bytes = wire::encode_catchup(&head);
        assert_eq!(wire::decode_catchup(&bytes, cap), Ok(head), "seed {seed}");
        for_mutations(&bytes, &mut rng, |m| {
            let Ok(got) = wire::decode_catchup(m, cap) else {
                return;
            };
            let again = wire::encode_catchup(&got);
            assert_eq!(
                wire::decode_catchup(&again, cap),
                Ok(got),
                "seed {seed}: re-encoded"
            );
        });
    }
}

#[test]
fn engine_sections_and_pause_ctl_round_trip() {
    for seed in 0..SEEDS {
        let mut rng = FuzzRng::new(seed ^ 0xE5EC);
        let sections = engine_sections(&mut rng);
        let bytes = wire::encode_engine_sections(&sections);
        assert_eq!(wire::decode_engine_sections(&bytes), Ok(sections), "seed {seed}");
        for_mutations(&bytes, &mut rng, |m| {
            let Ok(got) = wire::decode_engine_sections(m) else {
                return;
            };
            let again = wire::encode_engine_sections(&got);
            assert_eq!(
                wire::decode_engine_sections(&again),
                Ok(got),
                "seed {seed}: re-encoded"
            );
        });
        let record = control_record(&mut rng);
        let bytes = wire::encode_pause_ctl(&record);
        assert_eq!(
            wire::decode_pause_ctl(&bytes),
            Ok(record),
            "seed {seed}: pause ctl"
        );
    }
}

#[test]
fn generators_reach_the_protocol_limits() {
    // Over as many seeds as the properties use, the samples come near each decoder cap: inputs past the
    // byte-mask limit, seat ids past one varint byte, and counts and lengths in the top half of
    // their caps.
    let (mut input, mut seat, mut bodies_n, mut rows, mut section) = (0, 0, 0, 0, 0);
    for seed in 0..SEEDS {
        let mut rng = FuzzRng::new(seed);
        let cap = input_cap(seed);
        let pool: Vec<Vec<u8>> = (0..4).map(|_| vec![0; rng.below(cap + 1)]).collect();
        input = pool.iter().map(Vec::len).fold(input, usize::max);
        seat = seat.max(usize::from(seat_id(&mut rng).0));
        bodies_n = bodies_n.max(bodies(&mut rng).len());
        if let SeatStream::ProbeRows { hashes, .. } = seat_stream(&mut rng) {
            rows = rows.max(hashes.len());
        }
        section = engine_sections(&mut rng)
            .iter()
            .map(|s| s.bytes.len())
            .fold(section, usize::max);
    }
    let section_cap = MAX_ENGINE_SECTION_BYTES / MAX_ENGINE_SECTIONS;
    assert!(input > SMALL_INPUT, "longest input {input}");
    assert!(seat > 127, "largest seat id {seat}");
    assert!(bodies_n > MAX_FRAMES_PER_PAYLOAD / 2, "most bodies {bodies_n}");
    assert!(rows > MAX_PROBE_ROWS / 2, "most probe rows {rows}");
    assert!(section > section_cap / 2, "longest engine section {section}");
}

#[test]
fn encoders_cut_what_the_decoders_would_refuse() {
    // Values past the caps are cut on the way out, so what a peer sends always decodes.
    let mut rng = FuzzRng::new(7);
    let many = InputsMsg {
        votes: (0..MAX_VOTES_PER_DATAGRAM + 3)
            .map(|i| (i as u64, i as u64))
            .collect(),
        inputs: (0..MAX_INPUTS_PER_DATAGRAM + 9)
            .map(|i| Some(vec![i as u8]))
            .collect(),
        ..InputsMsg::default()
    };
    let got = wire::decode_inputs(&wire::encode_inputs(&many), SMALL_INPUT).expect("cut inputs decode");
    assert_eq!(got.votes.len(), MAX_VOTES_PER_DATAGRAM);
    assert_eq!(got.inputs.len(), MAX_INPUTS_PER_DATAGRAM);
    let rows = SeatStream::ProbeRows {
        from: 3,
        hashes: (0..MAX_PROBE_ROWS as u64 + 5).collect(),
    };
    match wire::decode_seat_stream(&wire::encode_seat_stream(&rows)) {
        Ok(SeatStream::ProbeRows { hashes, .. }) => assert_eq!(hashes.len(), MAX_PROBE_ROWS),
        other => panic!("probe rows: {other:?}"),
    }
    let long = ControlRecord {
        kind: MAX_CONTROL_KIND + 4,
        bytes: vec![1; MAX_CONTROL_RECORD_BYTES + 10],
    };
    let got = wire::decode_pause_ctl(&wire::encode_pause_ctl(&long)).expect("cut pause ctl decodes");
    assert_eq!(
        (got.kind, got.bytes.len()),
        (MAX_CONTROL_KIND, MAX_CONTROL_RECORD_BYTES)
    );
    let sections: Vec<ControlRecord> = (0..MAX_ENGINE_SECTIONS + 4)
        .map(|_| ControlRecord {
            kind: 1,
            bytes: vec![rng.byte(); 9 << 10],
        })
        .collect();
    let got =
        wire::decode_engine_sections(&wire::encode_engine_sections(&sections)).expect("cut sections decode");
    assert!(got.len() <= MAX_ENGINE_SECTIONS && !got.is_empty());
}
