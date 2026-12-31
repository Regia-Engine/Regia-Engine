// SPDX-License-Identifier: MPL-2.0
//! Soft-soil step cost (ADR-16973): four wheels on 4 cm cells.
//!
//! Ignored by default; run in release with:
//! `cargo test --release -p regia_phys_core --test soft_soil_bench -- --ignored --nocapture`

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_phys_core::soft_soil::{
    FlatSurface, Footprint, FootprintResult, SoilGrid, SoilGridConfig, SoilParams,
};
use regia_phys_core::{PinnedLibm, Vec3};

const DT: f32 = 1.0 / 120.0;

/// Four 0.8 m wheels of a car driving along +X at 5 m/s, 4 cm into the soil, at 15 % slip.
fn wheels(step: u32, list: &mut [Footprint; 4]) {
    let travel = 5.0 * DT * step as f32;
    for (n, (x, z)) in [(1.3_f32, 0.8_f32), (1.3, -0.8), (-1.3, 0.8), (-1.3, -0.8)]
        .into_iter()
        .enumerate()
    {
        list[n] = Footprint::wheel(n as u64, Vec3::new(x + travel, 0.36, z), Vec3::Z, 0.4, 0.15)
            .with_velocity(Vec3::new(5.0, 0.0, 0.0), Vec3::new(0.0, 0.0, -5.0 / (0.4 * 0.85)));
    }
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    let idx = (((sorted.len() - 1) as f64) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

#[expect(
    clippy::disallowed_methods,
    reason = "a wall-clock benchmark; the timing never feeds the simulation"
)]
fn run(name: &str, params: SoilParams, displacement: bool) {
    let mut grid = SoilGrid::new(SoilGridConfig {
        cell_size: 0.04,
        displacement,
        ..SoilGridConfig::new(params)
    })
    .unwrap();
    let mut out: Vec<FootprintResult> = Vec::new();
    let mut list = [Footprint::wheel(0, Vec3::ZERO, Vec3::Z, 0.4, 0.15); 4];
    let warmup = 240;
    let steps = 2400;
    for step in 0..warmup {
        wheels(step, &mut list);
        grid.step(&PinnedLibm, &FlatSurface(0.0), DT, &list, &mut out)
            .unwrap();
    }
    let mut times = Vec::with_capacity(steps as usize);
    let mut cells = 0_u64;
    for step in warmup..warmup + steps {
        wheels(step, &mut list);
        let t0 = std::time::Instant::now();
        let report = grid
            .step(&PinnedLibm, &FlatSurface(0.0), DT, &list, &mut out)
            .unwrap();
        times.push(t0.elapsed().as_secs_f64() * 1.0e6);
        cells += u64::from(report.contact_cells);
    }
    times.sort_by(f64::total_cmp);
    let mean = times.iter().sum::<f64>() / times.len() as f64;
    println!(
        "soft_soil_bench {name}: 4 wheels, 4 cm cells, {steps} steps: mean {mean:.1} us, median {:.1} us, p99 {:.1} us \
         per step; {:.0} contact cells per step; {} tiles; digest {:016x}",
        percentile(&times, 0.5),
        percentile(&times, 0.99),
        cells as f64 / f64::from(steps),
        grid.tile_count(),
        grid.digest(),
    );
}

#[test]
#[ignore = "benchmark: run in release with --ignored --nocapture"]
fn bench_four_wheels_4cm() {
    run("dry sand", SoilParams::DRY_SAND, true);
    run("clay mud", SoilParams::CLAY_MUD, true);
    run("dry sand, no side displacement", SoilParams::DRY_SAND, false);
}
