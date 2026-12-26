// SPDX-License-Identifier: MPL-2.0
//! A seat's frame budget (ADR-16198): what a decoded frame costs, and the most a frame body can
//! cost before it is decoded. A delta-coded body repeats a seat's previous input in one bit, so a
//! short payload can stand for far more input bytes than it carries; the seat checks each body's
//! worst case against the budget before decoding it and refuses the payload whole when it does
//! not fit ([`super::LockstepError::FrameBudget`]).

use super::wire::{FrameState, RawFrame};
use super::{FRAME_ENTRY_OVERHEAD_BYTES as OVERHEAD, MissingInputPolicy};

/// The most a frame decoded from `body` against `state` (the state before it) can cost.
///
/// Every seat listed after the body is a seat of `state` or one the body joins. A seat of
/// `state` steps with its base input (repeated, masked in place or held: the same length) or
/// with new bytes read from the body; a joined seat starts with no bytes. Membership changes
/// take at least 9 bits of the body each and control records at least 16, so the body lists at
/// most `body.len()` joins, `body.len()` membership changes and `body.len()` control records,
/// and the bytes it carries (new inputs and record bodies) are at most `body.len()`.
pub(crate) fn worst_body_cost(body: &[u8], state: &FrameState) -> usize {
    let bases = state
        .seats
        .values()
        .fold(0usize, |sum, base| sum.saturating_add(base.bytes.len()));
    let entries = state.seats.len().saturating_add(body.len().saturating_mul(3));
    entries
        .saturating_mul(OVERHEAD)
        .saturating_add(bases)
        .saturating_add(body.len())
}

/// What the frame `raw` costs once decoded; `state` is the state after it. An absent seat costs
/// its base input's length unless the missing-input policy steps it with nothing.
pub(crate) fn frame_cost(raw: &RawFrame, state: &FrameState, missing: MissingInputPolicy) -> usize {
    let held = |seat| {
        if missing == MissingInputPolicy::Empty {
            0
        } else {
            state.seats.get(seat).map_or(0, |base| base.bytes.len())
        }
    };
    let inputs = if raw.gap {
        state.seats.len().saturating_mul(OVERHEAD)
    } else {
        raw.entries.iter().fold(0usize, |sum, (seat, entry)| {
            let bytes = entry.as_ref().map_or_else(|| held(seat), Vec::len);
            sum.saturating_add(OVERHEAD).saturating_add(bytes)
        })
    };
    let control = raw.control.iter().fold(0usize, |sum, record| {
        sum.saturating_add(OVERHEAD).saturating_add(record.bytes.len())
    });
    inputs
        .saturating_add(raw.membership.len().saturating_mul(OVERHEAD))
        .saturating_add(control)
}

#[cfg(test)]
mod tests {
    use super::super::wire::{self, SeatDelta};
    use super::super::{MembershipChange, MembershipKind, SeatId};
    use super::*;

    fn state_with(seats: &[(u16, usize)]) -> FrameState {
        let mut state = FrameState::new(4);
        for &(seat, len) in seats {
            state.seats.insert(
                SeatId(seat),
                SeatDelta {
                    present: true,
                    bytes: vec![7; len],
                    seen: true,
                },
            );
        }
        state
    }

    /// Whatever a body decodes to, its cost stays under the worst case taken before decoding.
    #[test]
    fn a_decoded_frame_never_costs_more_than_its_worst_case() {
        let mut enc = state_with(&[(0, 40), (1, 0), (2, 9)]);
        let mut dec = enc.clone();
        let frames = [
            // Every seat repeats its base.
            RawFrame {
                tick: 1,
                delay_change: None,
                membership: Vec::new(),
                control: Vec::new(),
                gap: false,
                entries: vec![
                    (SeatId(0), Some(vec![7; 40])),
                    (SeatId(1), Some(Vec::new())),
                    (SeatId(2), Some(vec![7; 9])),
                ],
                match_end: false,
            },
            // Joins with new inputs, an absent seat and a control record.
            RawFrame {
                tick: 2,
                delay_change: None,
                membership: vec![
                    MembershipChange {
                        seat: SeatId(5),
                        kind: MembershipKind::Join,
                    },
                    MembershipChange {
                        seat: SeatId(1),
                        kind: MembershipKind::Leave,
                    },
                ],
                control: vec![wire::ControlRecord {
                    kind: 1,
                    bytes: vec![1, 2, 3],
                }],
                gap: false,
                entries: vec![
                    (SeatId(0), None),
                    (SeatId(2), Some(vec![1; 30])),
                    (SeatId(5), Some(vec![2; 64])),
                ],
                match_end: false,
            },
            // A gap frame.
            RawFrame {
                tick: 3,
                delay_change: None,
                membership: Vec::new(),
                control: Vec::new(),
                gap: true,
                entries: Vec::new(),
                match_end: false,
            },
        ];
        for frame in &frames {
            let body = wire::encode_frame_body(frame, &mut enc);
            let worst = worst_body_cost(&body, &dec);
            let raw = wire::decode_frame_body(&body, frame.tick, &mut dec, 1_024).expect("decodes");
            for policy in [MissingInputPolicy::Empty, MissingInputPolicy::Hold] {
                let cost = frame_cost(&raw, &dec, policy);
                assert!(
                    cost <= worst,
                    "tick {}: cost {cost} over worst {worst}",
                    frame.tick
                );
            }
        }
    }
}
