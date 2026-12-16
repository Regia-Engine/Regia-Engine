// SPDX-License-Identifier: MPL-2.0
//! Spec 122 § 7.2 and § 9: the 10 000-op replay gives the committed field hash and state term at every thread count
//! and on every target.

mod common;

use std::num::NonZeroUsize;

use common::{base, gen_log, hex};
use regia_voxel_core::{BrickCounts, VolumeId, replay};

/// Ops in the replay.
const OPS: usize = 10_000;
/// `field_hash` after the 10 000 generated ops on the base field.
const FIELD_HASH_10K: &str = "c772bcdab8f0869b072b89a50c75d397474b45b1ed9367e9c42c606dae339eb9";
/// `state_term` after the 10 000 generated ops on the base field.
const STATE_TERM_10K: u64 = 3_968_402_739_996_174_473;

fn threads(n: usize) -> NonZeroUsize {
    NonZeroUsize::new(n).expect("a positive thread count")
}

/// Replays the log at `n` threads and returns (field hash hex, state term, brick counts).
fn run(n: usize) -> (String, u64, Vec<(VolumeId, BrickCounts)>) {
    let field = replay(&base(), &gen_log(OPS), threads(n)).expect("every generated op is valid");
    (hex(&field.field_hash()), field.state_term(), field.brick_counts())
}

#[test]
fn replay_10k_ops_same_hash_at_1_2_3_16_threads() {
    let one = run(1);
    // The replay leaves a mixed field, so the hash pins real work: dense bricks in both volumes.
    for (id, counts) in &one.2 {
        assert!(counts.dense > 0, "volume {id:?} has no dense brick: {counts:?}");
    }
    assert_ne!(one.1, 0, "the state term moved");
    for n in [2, 3, 16] {
        assert_eq!(run(n), one, "{n} threads differ from 1 thread");
    }
    assert_eq!(
        (one.0.as_str(), one.1),
        (FIELD_HASH_10K, STATE_TERM_10K),
        "the committed constants"
    );
}

/// The same constants on the target this runs on (run on aarch64: the Mac and the Android test device).
#[test]
fn field_hash_is_the_committed_constant() {
    let (hash, term, _) = run(1);
    assert_eq!((hash.as_str(), term), (FIELD_HASH_10K, STATE_TERM_10K));
}
