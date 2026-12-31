// SPDX-License-Identifier: MPL-2.0
//! Erosion-map passes against the allocation counter, and the perf runs for the report.
//!
//! The measured peak is this thread's live-byte high water from
//! [`regia_test_utils::alloc_counter::peak_bytes`] with [`CountingAlloc`] installed as this
//! binary's global allocator. Worker threads allocate nothing: every buffer is created on the
//! calling thread and lent to the workers as row bands.

// A wrong fixture panics; the assertions are the check.
#![allow(clippy::unwrap_used)]

use regia_terrain::{
    AnisoThermalParams, ErosionMap, GridErosionParams, PlatformClass, grid_erode_checked,
    grid_erosion_peak_bytes, quantize_mask, synthetic_mountains, thermal_aniso_peak_bytes,
    thermal_erode_aniso_checked,
};
use regia_test_utils::alloc_counter::{CountingAlloc, peak_bytes, quiet_tracing};

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc::new();

fn grid_params(iterations: u32) -> GridErosionParams {
    GridErosionParams {
        iterations,
        threads: 4,
        ..GridErosionParams::default()
    }
}

fn aniso_params(iterations: u32) -> AnisoThermalParams {
    AnisoThermalParams {
        dip: [0.6, 0.8],
        talus_dip: 0.05,
        talus_scarp: 0.4,
        amount: 0.5,
        iterations,
        threads: 4,
    }
}

fn within_quarter(estimate: u64, measured: u64) -> f64 {
    (estimate as f64 - measured as f64).abs() / measured.max(1) as f64
}

#[test]
fn grid_estimate_within_25_percent_of_measured_peak() {
    quiet_tracing();
    let n = 1025u32;
    let estimate = grid_erosion_peak_bytes([n, n]);
    let budget = PlatformClass::Desktop.memory_budget();
    let (run, measured) = peak_bytes(|| {
        let mut h = synthetic_mountains(n, 1_000.0, 100.0, 9);
        grid_erode_checked(&mut h, [n, n], &grid_params(2), 9, budget).unwrap()
    });
    assert_eq!(run.report.steps[0].id, "grid_hydraulic");
    assert_eq!(run.report.totals.peak_bytes, estimate);
    let rel = within_quarter(estimate, measured);
    assert!(
        rel <= 0.25,
        "estimate {estimate} measured {measured} relative {rel}"
    );
}

#[test]
fn thermal_estimate_within_25_percent_of_measured_peak() {
    quiet_tracing();
    let n = 1025u32;
    let estimate = thermal_aniso_peak_bytes([n, n]);
    let budget = PlatformClass::Desktop.memory_budget();
    let (run, measured) = peak_bytes(|| {
        let mut h = synthetic_mountains(n, 1_000.0, 100.0, 9);
        thermal_erode_aniso_checked(&mut h, [n, n], &aniso_params(2), budget).unwrap()
    });
    assert_eq!(run.report.steps[0].id, "thermal_aniso");
    let rel = within_quarter(estimate, measured);
    assert!(
        rel <= 0.25,
        "estimate {estimate} measured {measured} relative {rel}"
    );
}

#[test]
fn a_4097_grid_fits_desktop_and_not_android() {
    let desktop = PlatformClass::Desktop.memory_budget();
    let android = PlatformClass::Android.memory_budget();
    assert!(grid_erosion_peak_bytes([4097, 4097]) <= desktop);
    assert!(thermal_aniso_peak_bytes([4097, 4097]) <= desktop);
    assert!(grid_erosion_peak_bytes([4097, 4097]) > android);
    assert!(grid_erosion_peak_bytes([2049, 2049]) <= android);
}

fn perf(n: u32, grid_iterations: u32, thermal_iterations: u32) {
    quiet_tracing();
    let budget = PlatformClass::Desktop.memory_budget();
    let (run, measured) = peak_bytes(|| {
        let mut h = synthetic_mountains(n, 1_000.0, 100.0, 21);
        grid_erode_checked(&mut h, [n, n], &grid_params(grid_iterations), 21, budget).unwrap()
    });
    let step = &run.report.steps[0];
    eprintln!(
        "PERF grid_hydraulic n={n} iterations={grid_iterations} ms={} estimate={} measured={measured} rel={:.4}",
        step.ms,
        step.peak_bytes,
        within_quarter(step.peak_bytes, measured)
    );
    let q = quantize_mask(run.maps.get(ErosionMap::Flow), [n, n], ErosionMap::Flow.curve()).unwrap();
    eprintln!("PERF flow mask size={:?} scale={}", q.size, q.scale);
    drop(q);
    drop(run);
    let (run, measured) = peak_bytes(|| {
        let mut h = synthetic_mountains(n, 1_000.0, 100.0, 21);
        thermal_erode_aniso_checked(&mut h, [n, n], &aniso_params(thermal_iterations), budget).unwrap()
    });
    let step = &run.report.steps[0];
    eprintln!(
        "PERF thermal_aniso n={n} iterations={thermal_iterations} ms={} estimate={} measured={measured} rel={:.4}",
        step.ms,
        step.peak_bytes,
        within_quarter(step.peak_bytes, measured)
    );
}

#[test]
#[ignore = "perf numbers for the report; run with --ignored --nocapture"]
fn perf_1025() {
    perf(1025, 200, 50);
}

#[test]
#[ignore = "perf numbers for the report; run with --ignored --nocapture"]
fn perf_4097() {
    perf(4097, 200, 50);
}
