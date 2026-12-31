// SPDX-License-Identifier: MPL-2.0
//! The default retarget bake keeps its output: the digest below is the bake of a code-built
//! stepping clip from before the solver and foot planting options existed.

#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "fixtures/retarget_rigs.rs"]
mod rigs;

use regia_animation::retarget::Retargeter;

/// The bake with default options, bit for bit. The digest is pinned on x86-64 only: other
/// targets fuse and sum differently in the math library's vector paths.
#[test]
fn existing_retarget_output_is_unchanged() {
    let (source, target) = (rigs::rig(&rigs::SOURCE), rigs::rig(&rigs::TARGET));
    let clip = rigs::stepping_clip(&rigs::SOURCE, &source, 2, 0.05);
    let baked = Retargeter::humanoid(&source, &target)
        .expect("pairs")
        .retarget_clip(&clip);
    let digest = (rigs::clip_digest(&clip), rigs::clip_digest(&baked));
    eprintln!("source {:#018x} baked {:#018x}", digest.0, digest.1);
    // One value per math path (ADR-5176): the first is glam's SIMD path, the second its scalar path
    // (`cross-platform-determinism`). Each is what the bake before ADR-16900 gives.
    let pinned = if cfg!(not(feature = "cross-platform-determinism")) {
        (0xccd6_198f_8ca1_3a87, 0x2458_95bb_5a14_e5ef)
    } else {
        (0x56fd_ecb9_89cf_c235, 0xcf6d_70c3_9673_a577)
    };
    if cfg!(target_arch = "x86_64") {
        assert_eq!(digest, pinned);
    }
}
