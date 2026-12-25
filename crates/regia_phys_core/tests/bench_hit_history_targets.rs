// SPDX-License-Identifier: MPL-2.0
//! Release benchmark for rewound oriented hit queries (ADR-16168): 400 yawing vehicles (an
//! oriented box and an offset capsule each) in a 64-tick `HitHistory`, queried three ways:
//!
//! - `raycast` at one fractional time against every entity (the shared-view-time path);
//! - `raycast_targets` with the one target the shot names, at its own view time;
//! - `raycast_targets` with all 400 targets, each at its own view time (the worst case).
//!
//! Ignored by default; run with:
//! `cargo test --release -p regia_phys_core --test bench_hit_history_targets -- --ignored --nocapture --test-threads 1`

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::hint::black_box;
use std::time::Instant;

use regia_phys_core::history::{
    HitHistory, HitHistorySettings, HitPart, HitRay, HitSample, HitTime, HitVolume, Quaternion, Transform,
    Vec3,
};

const TARGETS: u64 = 400;
const TICKS: u64 = 64;
const SIDE: u64 = 20;
const SPACING: f32 = 6.0;
const ROUNDS: u32 = 2_000;

/// A rotation about Y from a rational parameter: `normalize(0, t, 0, 1)` is a yaw of `2·atan(t)`,
/// which covers every yaw in (-180°, 180°) without trigonometry.
fn yaw_q(t: f32) -> Quaternion {
    let n = libm::sqrtf(1.0 + t * t);
    Quaternion::new(Vec3::new(0.0, t / n, 0.0), 1.0 / n)
}

fn centre(id: u64) -> Vec3 {
    Vec3::new((id % SIDE) as f32 * SPACING, 0.0, (id / SIDE) as f32 * SPACING)
}

fn yaw_param(id: u64, tick: u64) -> f32 {
    // Each vehicle turns at its own rate; the parameter wraps inside [-4, 4] (about ±152°).
    let raw = (id as f32 * 0.37 + tick as f32 * 0.21) % 8.0;
    raw - 4.0
}

fn history(parts: &[HitPart]) -> HitHistory {
    let mut h = HitHistory::new(HitHistorySettings {
        capacity_ticks: TICKS as u32,
        max_entities: TARGETS as u32,
        ..HitHistorySettings::default()
    })
    .unwrap();
    let mut samples = Vec::with_capacity(TARGETS as usize);
    for tick in 0..TICKS {
        samples.clear();
        samples.extend((0..TARGETS).map(|id| HitSample {
            id,
            pose: Transform::new(centre(id), yaw_q(yaw_param(id, tick))),
            parts,
        }));
        h.record(tick, &samples).unwrap();
    }
    h
}

/// Rays across the grid, one along each row at a height that crosses hulls and turrets.
fn rays() -> Vec<HitRay> {
    (0..SIDE)
        .map(|row| {
            let y = if row % 2 == 0 { 0.3 } else { 1.4 };
            HitRay::new(
                Vec3::new(-10.0, y, row as f32 * SPACING + 0.4),
                Vec3::new(1.0, 0.0, 0.02),
                200.0,
            )
            .unwrap()
        })
        .collect()
}

fn ns_per(rounds: u32, queries: usize, elapsed: std::time::Duration) -> f64 {
    elapsed.as_secs_f64() * 1e9 / (f64::from(rounds) * queries as f64)
}

#[test]
#[ignore = "release benchmark; run with --ignored --nocapture"]
#[expect(
    clippy::disallowed_methods,
    reason = "a wall-clock benchmark; the timing never feeds the simulation"
)]
fn rewound_oriented_queries_at_400_targets() {
    let parts = [
        HitPart::new(
            HitVolume::Box {
                half_extents: Vec3::new(2.4, 0.8, 1.1),
            },
            1,
        ),
        HitPart::new(
            HitVolume::Capsule {
                radius: 0.45,
                half_height: 0.5,
            },
            2,
        )
        .at(Transform::new(Vec3::new(-1.7, 1.4, 0.0), Quaternion::IDENTITY)),
    ];
    let h = history(&parts);
    let rays = rays();
    let time = HitTime::new(40, 0.35).unwrap();
    // Each row's first vehicle is the named target; the 400-target list spreads view times over
    // eight ticks, as a client holding some targets on older samples would send.
    let single: Vec<[(u64, HitTime); 1]> = (0..SIDE).map(|row| [(row * SIDE, time)]).collect();
    let all: Vec<(u64, HitTime)> = (0..TARGETS)
        .map(|id| (id, HitTime::new(36 + id % 8, 0.35).unwrap()))
        .collect();

    let mut hits = 0u64;
    let t0 = Instant::now();
    for _ in 0..ROUNDS {
        for ray in &rays {
            hits += u64::from(black_box(h.raycast(time, *ray, |_| true).unwrap()).is_some());
        }
    }
    let shared = ns_per(ROUNDS, rays.len(), t0.elapsed());

    let t0 = Instant::now();
    for _ in 0..ROUNDS {
        for (ray, target) in rays.iter().zip(&single) {
            hits += u64::from(black_box(h.raycast_targets(*ray, target).unwrap()).is_some());
        }
    }
    let one = ns_per(ROUNDS, rays.len(), t0.elapsed());

    let rounds_all = ROUNDS / 4;
    let t0 = Instant::now();
    for _ in 0..rounds_all {
        for ray in &rays {
            hits += u64::from(black_box(h.raycast_targets(*ray, &all).unwrap()).is_some());
        }
    }
    let every = ns_per(rounds_all, rays.len(), t0.elapsed());

    assert!(hits > 0, "the rays must cross some vehicles");
    eprintln!("hit_history_targets targets={TARGETS} ticks={TICKS} parts=2");
    eprintln!("  raycast(shared time, all 400)       {shared:>10.0} ns/query");
    eprintln!("  raycast_targets(1 target)           {one:>10.0} ns/query");
    eprintln!("  raycast_targets(400 targets, 8 ticks) {every:>8.0} ns/query");
}
