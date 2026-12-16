// SPDX-License-Identifier: MPL-2.0
//! Bake reports and the pre-run memory estimate.
//!
//! The measured peak is this thread's live-byte high water from
//! [`regia_test_utils::alloc_counter::peak_bytes`] with [`CountingAlloc`] installed as
//! this binary's global allocator. That counter records the sizes the program asked for,
//! not a field the estimate writes into the report.

// A wrong fixture panics; the assertions are the check.
#![allow(clippy::unwrap_used)]

use regia_terrain::{BakeError, BakePlan, BakeStep, ErosionParams, PlatformClass, bake, estimate_peak_bytes};
use regia_test_utils::alloc_counter::{CountingAlloc, peak_bytes, quiet_tracing};

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc::new();

fn erosion_one_droplet() -> ErosionParams {
    ErosionParams {
        droplets: 1,
        max_steps: 8,
        ..ErosionParams::default()
    }
}

fn plan(resolution: u32, steps: Vec<BakeStep>) -> BakePlan {
    BakePlan {
        resolution,
        seed: 0x07e7_7a11,
        world_width: 1_000.0,
        height_scale: 100.0,
        steps,
        erosion: erosion_one_droplet(),
        talus: 1.0e9,
        amount: 0.5,
        thermal_iterations: 0,
    }
}

/// `n²` f32 samples plus one `n²` f64 working copy, the buffers a mountains step and one
/// erosion step hold at the same time.
fn working_set(n: u64) -> u64 {
    n * n * 4 + n * n * 8
}

#[test]
fn estimate_within_25_percent_of_measured_peak_on_4097() {
    quiet_tracing();
    let plan = plan(
        4097,
        vec![BakeStep::Mountains, BakeStep::Droplet, BakeStep::Thermal],
    );
    let estimate = estimate_peak_bytes(&plan).expect("4097 plan is valid");
    let budget = PlatformClass::Desktop.memory_budget();
    assert!(estimate <= budget, "estimate {estimate} desktop {budget}");
    assert_eq!(estimate, working_set(4097));
    let (report, measured) = peak_bytes(|| bake(&plan, budget).expect("4097 fits desktop"));
    assert_eq!(report.seed, plan.seed);
    assert_eq!(report.steps.len(), 3);
    assert_eq!(report.steps[0].id, "mountains");
    assert_eq!(report.steps[1].id, "droplet");
    assert_eq!(report.steps[2].id, "thermal");
    assert_eq!(report.totals.steps, 3);
    assert_eq!(report.totals.peak_bytes, estimate);
    let rel = (estimate as f64 - measured as f64).abs() / measured.max(1) as f64;
    assert!(
        rel <= 0.25,
        "estimate {estimate} measured {measured} relative {rel} (CountingAlloc peak_bytes)"
    );
}

#[test]
fn over_budget_refuses_before_allocation() {
    quiet_tracing();
    let plan = plan(8193, vec![BakeStep::Mountains]);
    let budget = PlatformClass::Android.memory_budget();
    let estimate = estimate_peak_bytes(&plan).expect("8193 plan is valid");
    assert!(estimate > budget, "estimate {estimate} android {budget}");
    let grid = 8193u64 * 8193 * 4;
    let (result, measured) = peak_bytes(|| bake(&plan, budget));
    match result {
        Err(BakeError::LimitExceeded {
            limit,
            estimate: got,
            budget: got_budget,
        }) => {
            assert_eq!(limit, "memory_bytes");
            assert_eq!(got, estimate);
            assert_eq!(got_budget, budget);
        }
        other => panic!("expected limit_exceeded before allocation, got {other:?}"),
    }
    assert!(
        measured < (1 << 20) && measured < grid,
        "refusal allocated {measured} bytes; a heightfield is {grid}"
    );
}
