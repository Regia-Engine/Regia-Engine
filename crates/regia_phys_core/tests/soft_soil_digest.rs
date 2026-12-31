// SPDX-License-Identifier: MPL-2.0
//! The soft-soil grid's digest (ADR-16973) must not depend on how the run was driven: a save and
//! load in the middle, the worker count, and the order the footprints were handed in all leave the
//! same state, bit for bit.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_phys_core::soft_soil::{
    Footprint, FootprintResult, SoilGrid, SoilGridConfig, SoilParams, SoilSurface,
};
use regia_phys_core::state::{self, DetReadLimits};
use regia_phys_core::{PinnedLibm, TaskExecutor, Vec3};

const DT: f32 = 1.0 / 120.0;
const STEPS: u32 = 240;

/// Uneven ground from plain arithmetic, so every host samples the same heights.
struct Rolling;

impl SoilSurface for Rolling {
    fn height(&self, x: f32, z: f32) -> f32 {
        0.01 * x - 0.004 * z + 0.002 * x * z
    }
}

struct ScopedThreads(usize);

impl TaskExecutor for ScopedThreads {
    fn max_concurrency(&self) -> usize {
        self.0
    }

    fn run_workers(&self, worker_count: usize, f: &(dyn Fn(usize) + Sync)) {
        let actual = worker_count.clamp(1, self.0);
        if actual <= 1 {
            f(0);
            return;
        }
        std::thread::scope(|scope| {
            for worker in 1..actual {
                scope.spawn(move || f(worker));
            }
            f(0);
        });
    }
}

/// Four wheels, six track pads and a plate, all moved by prescribed motion so the footprints of a
/// step depend on the step number alone.
fn footprints(step: u32) -> Vec<Footprint> {
    let t = DT * step as f32;
    let travel = 2.0 * t;
    let mut list = Vec::new();
    for (n, (x, z)) in [(0.8_f32, 1.2_f32), (0.8, -1.2), (-0.8, 1.2), (-0.8, -1.2)]
        .into_iter()
        .enumerate()
    {
        let x = x + travel;
        let center = Vec3::new(x, Rolling.height(x, z) + 0.4 - 0.03, z);
        list.push(
            Footprint::wheel(10 + n as u64, center, Vec3::Z, 0.4, 0.15)
                .with_velocity(Vec3::new(2.0, 0.0, 0.0), Vec3::new(0.0, 0.0, -6.0)),
        );
    }
    for n in 0..6_u32 {
        let x = -1.5 + 0.45 * n as f32 + 0.5 * t;
        let z = 3.0;
        let center = Vec3::new(x, Rolling.height(x, z) + 0.02 - 0.025, z);
        list.push(
            Footprint::track_pad(20 + u64::from(n), center, Vec3::X, Vec3::Y, 0.2, 0.25, 0.02)
                .with_velocity(Vec3::new(0.5, 0.0, 0.0), Vec3::ZERO)
                .with_belt_speed(0.8),
        );
    }
    let center = Vec3::new(-2.0, Rolling.height(-2.0, -2.0) - 0.0002 * step as f32, -2.0);
    list.push(
        Footprint::plate(
            30,
            center,
            Vec3::X,
            Vec3::Y,
            &[[-0.2, -0.2], [0.25, -0.15], [0.3, 0.1], [0.0, 0.3], [-0.25, 0.15]],
        )
        .unwrap()
        .with_velocity(Vec3::new(0.0, -0.0002 / DT, 0.0), Vec3::ZERO),
    );
    list
}

fn new_grid(max_tiles: u32) -> SoilGrid {
    SoilGrid::new(SoilGridConfig {
        cell_size: 0.04,
        max_tiles,
        ..SoilGridConfig::new(SoilParams::LOAM)
    })
    .unwrap()
}

/// A word over every bit of a step's results, folded in footprint-id order.
fn fold_results(word: &mut u64, list: &[Footprint], results: &[FootprintResult]) {
    let mut by_id: Vec<(u64, &FootprintResult)> = list.iter().map(|f| f.id).zip(results).collect();
    by_id.sort_by_key(|(id, _)| *id);
    let mut put = |bits: u32| {
        *word = (*word ^ u64::from(bits)).wrapping_mul(0x0000_0100_0000_01b3);
    };
    for (_, r) in by_id {
        for v in [r.force, r.torque] {
            put(v.x.to_bits());
            put(v.y.to_bits());
            put(v.z.to_bits());
        }
        for s in [r.mean_sinkage, r.motion_resistance, r.slip_ratio, r.contact_area] {
            put(s.to_bits());
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Outcome {
    digest: u64,
    results: u64,
}

#[derive(Clone, Copy)]
enum Order {
    Given,
    Reversed,
    Rotated,
}

fn run(max_tiles: u32, order: Order, workers: usize, reload_at: Option<u32>) -> Outcome {
    let exec = ScopedThreads(workers);
    let mut grid = new_grid(max_tiles);
    let mut out = Vec::new();
    let mut results = 0xcbf2_9ce4_8422_2325_u64;
    for step in 0..STEPS {
        if reload_at == Some(step) {
            let bytes = state::to_bytes(&grid).unwrap();
            let before = grid.digest();
            grid = state::from_bytes::<SoilGrid>(&bytes, DetReadLimits::DEFAULT).unwrap();
            assert_eq!(grid.digest(), before, "a loaded grid has another digest");
            assert_eq!(
                state::to_bytes(&grid).unwrap(),
                bytes,
                "a loaded grid saves other bytes"
            );
        }
        let mut list = footprints(step);
        match order {
            Order::Given => {}
            Order::Reversed => list.reverse(),
            Order::Rotated => list.rotate_left(step as usize % 11),
        }
        if workers > 1 {
            grid.step_with(&PinnedLibm, &Rolling, DT, &list, &mut out, &exec, workers)
                .unwrap();
        } else {
            grid.step(&PinnedLibm, &Rolling, DT, &list, &mut out).unwrap();
        }
        fold_results(&mut results, &list, &out);
    }
    Outcome {
        digest: grid.digest(),
        results,
    }
}

#[test]
fn soil_digest_is_stable() {
    let base = run(4096, Order::Given, 1, None);
    assert_ne!(
        base.digest,
        new_grid(4096).digest(),
        "the run left the grid untouched"
    );
    assert_eq!(
        run(4096, Order::Given, 1, Some(STEPS / 2)),
        base,
        "save and load in the middle"
    );
    assert_eq!(
        run(4096, Order::Given, 1, Some(1)),
        base,
        "save and load after the first step"
    );
    assert_eq!(
        run(4096, Order::Reversed, 1, None),
        base,
        "footprints in reverse order"
    );
    assert_eq!(
        run(4096, Order::Rotated, 1, None),
        base,
        "footprints rotated each step"
    );
    assert_eq!(run(4096, Order::Given, 8, None), base, "8 workers");
    assert_eq!(
        run(4096, Order::Rotated, 8, Some(STEPS / 3)),
        base,
        "8 workers, rotated, with a reload"
    );
    // `step_with` on one worker takes the same path as `step`.
    let exec = ScopedThreads(1);
    let mut grid = new_grid(4096);
    let mut out = Vec::new();
    for step in 0..STEPS {
        grid.step_with(&PinnedLibm, &Rolling, DT, &footprints(step), &mut out, &exec, 1)
            .unwrap();
    }
    assert_eq!(grid.digest(), base.digest, "step_with on one worker");
}

#[test]
fn soil_eviction_is_deterministic() {
    // 24 tiles cannot hold the whole run: idle tiles are dropped, by a rule that reads only the
    // saved state.
    let base = run(24, Order::Given, 1, None);
    let roomy = run(4096, Order::Given, 1, None);
    assert_ne!(base.digest, roomy.digest, "the small budget never evicted a tile");
    assert_eq!(
        run(24, Order::Given, 1, Some(STEPS / 2)),
        base,
        "save and load in the middle"
    );
    assert_eq!(
        run(24, Order::Reversed, 8, None),
        base,
        "8 workers, reverse order"
    );
    assert_eq!(
        run(24, Order::Rotated, 1, Some(7)),
        base,
        "rotated, with a reload"
    );
}

#[test]
fn soil_state_refuses_damage() {
    let mut grid = new_grid(4096);
    let mut out = Vec::new();
    for step in 0..20 {
        grid.step(&PinnedLibm, &Rolling, DT, &footprints(step), &mut out)
            .unwrap();
    }
    let bytes = state::to_bytes(&grid).unwrap();
    assert!(state::from_bytes::<SoilGrid>(&bytes[..bytes.len() / 2], DetReadLimits::DEFAULT).is_err());
    let framed = state::snapshot(&grid, 20).unwrap();
    let (tick, back) = state::restore::<SoilGrid>(&framed).unwrap();
    assert_eq!(tick, 20);
    assert_eq!(back.digest(), grid.digest());
    assert_eq!(back.tick(), grid.tick());
}
