// SPDX-License-Identifier: MPL-2.0
//! The surf block renderer allocates nothing once the engine exists, and the
//! surf sources do not take a data-structure guard.

use regia_audio::StealPolicy;
use regia_audio::surf::{self, REFERENCE_DIGEST};
use regia_test_utils::alloc_counter::{self, CountingAlloc};

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc::new();

fn allocations() -> u64 {
    alloc_counter::thread_allocs()
}

#[test]
fn render_block_allocates_nothing_after_warmup() {
    let mut engine = surf::SurfEngine::new(48_000.0, 1, 32, StealPolicy::Oldest);
    engine.set_listener_distance_m(4.0);
    engine.push_shore(surf::ShoreBreak {
        breaker_foam: 1.0,
        shore_foam: 0.8,
        distance_m: 4.0,
        azimuth: 0.2,
    });
    engine.publish();
    let mut left = [0.0f32; 128];
    let mut right = [0.0f32; 128];
    engine.render_block(&mut left, &mut right);
    let before = allocations();
    for _ in 0..64 {
        engine.render_block(&mut left, &mut right);
    }
    assert_eq!(allocations() - before, 0, "surf render_block allocated");
    assert!(left.iter().chain(right.iter()).all(|sample| sample.is_finite()));
}

#[test]
fn surf_sources_do_not_name_a_guard() {
    const FILES: [&str; 6] = [
        include_str!("../src/surf/mod.rs"),
        include_str!("../src/surf/math.rs"),
        include_str!("../src/surf/random.rs"),
        include_str!("../src/surf/rings.rs"),
        include_str!("../src/surf/synth.rs"),
        include_str!("../src/surf/wind.rs"),
    ];
    const NEEDLES: [&str; 4] = ["Mutex", "RwLock", "parking_lot", ".lock("];
    for source in FILES {
        for needle in NEEDLES {
            assert!(!source.contains(needle), "{needle} appears in a surf source");
        }
    }
}

#[test]
fn the_offline_digest_matches_the_pin() {
    let digest = surf::reference_digest();
    assert_eq!(digest, surf::reference_digest());
    assert_eq!(digest, REFERENCE_DIGEST, "pin {digest:#018x}");
}
