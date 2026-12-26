// SPDX-License-Identifier: MPL-2.0
//! GPU pair lists against the CPU tree. No timing asserts.

use regia_phys_gpu_spike::gpu::GpuBroadphase;
use regia_phys_gpu_spike::{DebrisBody, overlapping_pairs, scattered};

fn body(center: [f32; 3], extent: [f32; 3], velocity: [f32; 3], kind: u32) -> DebrisBody {
    DebrisBody {
        center,
        extent,
        velocity,
        kind,
    }
}

fn check(gpu: &GpuBroadphase, bodies: &[DebrisBody], dt: f32) {
    let prepared = match gpu.prepare(bodies, dt) {
        Ok(prepared) => prepared,
        Err(err) => panic!("{err}"),
    };
    let run = match gpu.execute(&prepared) {
        Ok(run) => run,
        Err(err) => panic!("{err}"),
    };
    assert!(!run.stack_overflow, "stack overflow n={}", bodies.len());
    assert!(!run.pair_overflow, "pair overflow n={}", bodies.len());
    assert!(!run.refit_incomplete, "refit incomplete n={}", bodies.len());
    let want = match overlapping_pairs(bodies, dt) {
        Ok(pairs) => pairs,
        Err(err) => panic!("{err}"),
    };
    assert_eq!(run.pairs, want, "n={} dt={dt}", bodies.len());
}

#[test]
fn gpu_pairs_match_the_cpu_tree() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let gpu = match GpuBroadphase::open() {
        Ok(gpu) => gpu,
        Err(err) => panic!("headless GPU did not open: {err}"),
    };
    check(&gpu, &[], 0.0);
    check(&gpu, &[body([0.0; 3], [0.45, 0.0, 0.0], [0.0; 3], 0)], 0.0);
    check(
        &gpu,
        &[
            body([0.0; 3], [0.45, 0.0, 0.0], [0.0; 3], 0),
            body([0.5, 0.0, 0.0], [0.45, 0.0, 0.0], [0.0; 3], 0),
        ],
        0.0,
    );
    check(
        &gpu,
        &[
            body([0.0; 3], [0.45, 0.0, 0.0], [0.0; 3], 0),
            body([3.0, 0.0, 0.0], [0.45, 0.0, 0.0], [0.0; 3], 0),
        ],
        0.0,
    );
    check(
        &gpu,
        &[
            body([0.0; 3], [0.5; 3], [0.0; 3], 1),
            body([1.0, 0.0, 0.0], [0.5; 3], [0.0; 3], 1),
        ],
        0.0,
    );
    let identical = vec![body([1.0, 2.0, 3.0], [0.45, 0.0, 0.0], [0.0; 3], 0); 16];
    check(&gpu, &identical, 0.0);
    check(&gpu, &scattered(64, 1), 0.0);
    check(&gpu, &scattered(256, 9), 0.0);
    check(
        &gpu,
        &[
            body([0.0; 3], [0.45, 0.0, 0.0], [0.05, 0.0, 0.0], 0),
            body([0.2, 0.0, 0.0], [0.45, 0.0, 0.0], [0.0; 3], 0),
            body([8.0, 0.0, 0.0], [0.3, 0.0, 0.0], [0.0; 3], 0),
        ],
        0.05,
    );
}

/// One device at a time. Concurrent Vulkan device churn can live-lock a driver.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
