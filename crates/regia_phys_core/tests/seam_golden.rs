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

/// The folded hash of the crowd scene at step 600. Recorded under the `(R * I) * Rᵀ` inertia rotation order
/// and the tight no-hit CCD end box (ADR-14732, ADR-14881); with both reverted, the earlier `R * (I * Rᵀ)` order
/// and a speculative-inflated end box, the scene gives `0xedf8_8c80_b65c_91b0`.
const LOCKED_SEAM_CROWD_600: u64 = 0x8ac7_1250_1faf_3ea9;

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
