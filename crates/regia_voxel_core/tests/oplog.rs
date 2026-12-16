// SPDX-License-Identifier: MPL-2.0
//! Spec 122 § 7.1 and § 7.2: the `VXOL` v1 encoding, its refusals, and replay's failing-op index.
//!
//! `tests/fixtures/ops_100.vxol` holds the first 100 generated ops, written by a separate implementation of the
//! § 7.3 generator and the § 7.1 encoding, so it pins both.

mod common;

use std::num::NonZeroUsize;

use common::{SplitMix64, base, gen_log};
use regia_voxel_core::{
    CsgMode, Material, OPLOG_VERSION, Op, OpError, OpLog, OpLogError, ReplayError, Shape, replay,
};

const FIXTURE: &[u8] = include_bytes!("fixtures/ops_100.vxol");

fn decode_err(bytes: &[u8]) -> OpLogError {
    OpLog::decode(bytes).expect_err("a refused encoding")
}

/// The fixture with record `index`'s byte `at` set to `value`.
fn with_byte(index: usize, at: usize, value: u8) -> Vec<u8> {
    let mut bytes = FIXTURE.to_vec();
    bytes[12 + 32 * index + at] = value;
    bytes
}

/// The fixture with record `index`'s word `word` (0..7) set to `value`.
fn with_word(index: usize, word: usize, value: i32) -> Vec<u8> {
    with_words(index, &[(word, value)])
}

/// The fixture with record `index`'s words set to the given values: each entry is `(word 0..7, value)`.
fn with_words(index: usize, words: &[(usize, i32)]) -> Vec<u8> {
    let mut bytes = FIXTURE.to_vec();
    for &(word, value) in words {
        let at = 12 + 32 * index + 4 + 4 * word;
        bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }
    bytes
}

/// The first record of each shape kind in the fixture.
fn first_of(kind: u8) -> usize {
    (0..100)
        .find(|&i| FIXTURE[12 + 32 * i + 2] == kind)
        .expect("the fixture has every shape kind")
}

#[test]
fn oplog_round_trip_and_refusals() {
    let log = gen_log(100);
    let mut bytes = Vec::new();
    log.encode(&mut bytes);
    assert_eq!(bytes.len(), 12 + 32 * 100);
    assert_eq!(
        bytes, FIXTURE,
        "the encoding of the first 100 generated ops is the committed fixture"
    );
    let decoded = OpLog::decode(FIXTURE).expect("the fixture decodes");
    assert_eq!(decoded, log);
    assert_eq!(
        OpLog::decode(&{
            let mut empty = Vec::new();
            OpLog::new().encode(&mut empty);
            empty
        }),
        Ok(OpLog::new())
    );

    // Header refusals.
    let mut newer = FIXTURE.to_vec();
    newer[4] = 2;
    assert_eq!(decode_err(&newer), OpLogError::NewerVersion(2));
    assert_eq!(decode_err(&newer).code(), "oplog_newer_version");
    let mut magic = FIXTURE.to_vec();
    magic[0] = b'X';
    assert_eq!(decode_err(&magic), OpLogError::Corrupt { offset: 0 });
    let mut zero = FIXTURE.to_vec();
    zero[4] = 0;
    assert_eq!(decode_err(&zero).code(), "oplog_corrupt");
    assert_eq!(decode_err(&FIXTURE[..7]).code(), "oplog_corrupt");
    // Truncated, a trailing byte, and counts that disagree with the length.
    assert_eq!(decode_err(&FIXTURE[..FIXTURE.len() - 1]).code(), "oplog_corrupt");
    let mut trailing = FIXTURE.to_vec();
    trailing.push(0);
    assert_eq!(
        decode_err(&trailing),
        OpLogError::Corrupt {
            offset: 12 + 32 * 100
        }
    );
    let mut fewer = FIXTURE.to_vec();
    fewer[8] = 99;
    assert_eq!(decode_err(&fewer), OpLogError::Corrupt { offset: 12 + 32 * 99 });
    let mut more = FIXTURE.to_vec();
    more[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
    assert_eq!(
        decode_err(&more),
        OpLogError::Corrupt {
            offset: 12 + 32 * 100
        }
    );

    // Record refusals name the record.
    let bad_op = |index: usize| OpLogError::BadOp {
        index: u32::try_from(index).expect("fits"),
    };
    assert_eq!(decode_err(&with_byte(17, 0, 3)), bad_op(17), "unknown mode");
    assert_eq!(decode_err(&with_byte(17, 2, 3)), bad_op(17), "unknown shape");
    assert_eq!(decode_err(&with_byte(17, 3, 1)), bad_op(17), "reserved byte");
    assert_eq!(decode_err(&with_byte(17, 3, 1)).code(), "oplog_bad_op");
    let carve = (0..100).find(|&i| FIXTURE[12 + 32 * i] == 0).expect("a carve");
    assert_eq!(
        decode_err(&with_byte(carve, 1, 2)),
        bad_op(carve),
        "carve with a material"
    );
    let fill = (0..100).find(|&i| FIXTURE[12 + 32 * i] == 1).expect("a fill");
    assert_eq!(
        decode_err(&with_byte(fill, 1, 0)),
        bad_op(fill),
        "fill with material 0"
    );
    let (sphere, capsule, cube) = (first_of(0), first_of(1), first_of(2));
    for word in 4..7 {
        assert_eq!(
            decode_err(&with_word(sphere, word, 1)),
            bad_op(sphere),
            "sphere padding word {word}"
        );
    }
    assert_eq!(
        decode_err(&with_word(cube, 6, 1)),
        bad_op(cube),
        "box padding word"
    );
    assert_eq!(decode_err(&with_word(sphere, 3, 0)), bad_op(sphere), "radius 0");
    assert_eq!(
        decode_err(&with_word(capsule, 6, 16_001)),
        bad_op(capsule),
        "radius past the bound"
    );
    assert_eq!(
        decode_err(&with_word(capsule, 3, 1 << 25)),
        bad_op(capsule),
        "coordinate past the bound"
    );
    // Both ends of the first axis at the i32 limits: the difference is 2^32 - 1 and its square does not fit i64.
    let far_ends = with_words(capsule, &[(0, i32::MIN), (3, i32::MAX)]);
    assert_eq!(
        decode_err(&far_ends),
        bad_op(capsule),
        "capsule ends whose squared difference overflows"
    );
    let min_x = i32::from_le_bytes(
        FIXTURE[12 + 32 * cube + 4..12 + 32 * cube + 8]
            .try_into()
            .expect("4 bytes"),
    );
    assert_eq!(
        decode_err(&with_word(cube, 3, min_x)),
        bad_op(cube),
        "box with min == max"
    );
}

/// Spec 122 § 7.1: `decode` takes bytes the crate does not trust, so every input gets an answer (a log or one of
/// the three errors) and nothing panics. An accepted encoding is canonical: it encodes to itself.
#[test]
fn decode_answers_every_input() {
    let mut rng = SplitMix64::new(0x0000_0000_00C0_FFEE);
    // Answers seen: a log, a newer version, a bad op, corrupt.
    let mut seen = [0u32; 4];
    for round in 0..6_000u32 {
        let byte = |rng: &mut SplitMix64| (rng.next_u64() >> 56) as u8;
        let bytes = match round % 3 {
            // The fixture with one to three words of one record replaced by a small or an arbitrary value.
            0 => {
                let mut bytes = FIXTURE.to_vec();
                let record = rng.below(100) as usize;
                for _ in 0..1 + rng.below(3) {
                    let at = 12 + 32 * record + 4 + 4 * rng.below(7) as usize;
                    let value = if rng.below(2) == 0 {
                        rng.range(-20_000, 20_000)
                    } else {
                        i32::from_le_bytes((rng.next_u64() as u32).to_le_bytes())
                    };
                    bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
                }
                bytes
            }
            // The magic, a version from 1 to 3, any count up to 199, then random bytes.
            1 => {
                let mut bytes = b"VXOL".to_vec();
                bytes.extend_from_slice(&u32::try_from(1 + rng.below(3)).expect("fits").to_le_bytes());
                bytes.extend_from_slice(&u32::try_from(rng.below(200)).expect("fits").to_le_bytes());
                let len = rng.below(3 * 32 + 5);
                bytes.extend((0..len).map(|_| byte(&mut rng)));
                bytes
            }
            // Raw bytes.
            _ => (0..rng.below(40)).map(|_| byte(&mut rng)).collect(),
        };
        let answer = match OpLog::decode(&bytes) {
            Ok(log) => {
                let mut again = Vec::new();
                log.encode(&mut again);
                assert_eq!(
                    again, bytes,
                    "round {round}: an accepted encoding encodes to itself"
                );
                0
            }
            Err(OpLogError::NewerVersion(version)) => {
                assert!(version > OPLOG_VERSION, "round {round}: version {version}");
                1
            }
            Err(OpLogError::BadOp { index }) => {
                assert!(
                    12 + 32 * index as usize <= bytes.len(),
                    "round {round}: op {index}"
                );
                2
            }
            Err(OpLogError::Corrupt { offset }) => {
                assert!(offset <= bytes.len() as u64, "round {round}: byte {offset}");
                3
            }
        };
        seen[answer] += 1;
    }
    // Every answer was reached, so each row above ran.
    assert!(seen.iter().all(|&n| n > 0), "{seen:?}");
}

#[test]
fn replay_names_the_failing_op() {
    let mut log: OpLog = gen_log(3).ops().iter().copied().collect();
    log.push(Op {
        mode: CsgMode::Fill(Material(0)),
        shape: Shape::Sphere {
            center_mm: [0, 0, 0],
            radius_mm: 500,
        },
    });
    log.push(Op {
        mode: CsgMode::Carve,
        shape: Shape::Sphere {
            center_mm: [0, 0, 0],
            radius_mm: 0,
        },
    });
    let base = base();
    let hash = base.field_hash();
    let err = replay(&base, &log, NonZeroUsize::MIN).expect_err("op 3 is refused");
    assert_eq!(
        err,
        ReplayError {
            index: 3,
            error: OpError::BadMaterial
        }
    );
    assert_eq!(err.code(), "voxel_op_bad_material");
    assert_eq!(base.field_hash(), hash, "replay works on a clone");
    let ok = replay(&base, &gen_log(3), NonZeroUsize::MIN).expect("valid ops");
    assert_ne!(ok.field_hash(), hash);
}
