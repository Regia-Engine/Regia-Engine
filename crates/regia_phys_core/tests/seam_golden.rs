// SPDX-License-Identifier: MPL-2.0
//! Strict hash golden of the controller seam (`regia_phys_core::seam`, ADR-14779): the 20-controller,
//! 200-body crowd stepped 600 ticks in [`Mode::Strict`] and [`Mode::Fast`]. Both modes must agree,
//! and the folded per-tick state and event hashes must match the locked constant. The test prints
//! one `PLATFORM LEGS:` line so x86-64, aarch64 and downstream platform legs can be compared.

#[path = "support/rng.rs"]
mod rng;
#[path = "support/seam_scene.rs"]
mod seam_scene;

use regia_phys_core::collide::step::NoStatics;
use regia_phys_core::det_math::Mode;
use regia_phys_core::hash::{Mix, STATE_HASH_TAG, StateHash};
use seam_scene::{DT, crowd, event_digest};

/// The folded state of the crowd at step 600, including sustained contact at the seam.
const LOCKED_SEAM_CROWD_600: u64 = 0x184f_d2b2_4e5a_76af;

fn run_crowd(mode: Mode) -> u64 {
    let mut seam = crowd(mode);
    let mut mix = Mix::new(STATE_HASH_TAG);
    for _ in 0..600 {
        seam.step(DT, &NoStatics);
        mix.u64(seam.state_hash());
        mix.u64(event_digest(seam.events()));
    }
    mix.finish()
}

#[test]
fn seam_crowd_golden() {
    let strict = run_crowd(Mode::Strict);
    let fast = run_crowd(Mode::Fast);
    println!("PLATFORM LEGS: seam_crowd_golden 0x{strict:016x}");
    assert_eq!(strict, fast, "seam_crowd_golden: Strict and Fast diverged");
    assert_eq!(
        strict, LOCKED_SEAM_CROWD_600,
        "seam_crowd_golden moved: got 0x{strict:016x}"
    );
}
