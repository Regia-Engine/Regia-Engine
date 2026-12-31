// SPDX-License-Identifier: MPL-2.0
//! Release-mode benchmarks for one node-beam frame: 72 nodes and 404 beams (a 4 x 3 x 6 grid with
//! every cell face braced on both diagonals), and two grids at the 256-node budget, a long one with
//! a narrow band and a flat one with a wide band.
//!
//! Run with:
//! `cargo test --release -p regia_phys_core --test node_beam_bench -- --ignored --nocapture --test-threads 1`
//!
//! Prints timings only; asserts no wall-clock budgets.

use std::time::Instant;

use regia_phys_core::float::{det_max_f64, det_min_f64};
use regia_phys_core::node_beam::{
    BeamMaterial, BoxFrameDef, ContactPlane, NodeBeamFrame, SolverConfig, StepInput, StiffRegion,
};
use regia_phys_core::{Quaternion, Vec3};

const DT: f32 = 1.0 / 60.0;

fn bench_frame(cells: [u32; 3], substeps: u8) -> NodeBeamFrame {
    let mut def = BoxFrameDef {
        bounds_min: Vec3::new(-0.9, -0.6, -2.2),
        bounds_max: Vec3::new(0.9, 0.6, 2.2),
        cells,
        mass: 1200.0,
        material: BeamMaterial::STEEL_TUBE,
        engine_block: Some(StiffRegion {
            min: Vec3::new(-1.0, -0.7, 1.2),
            max: Vec3::new(1.0, 0.7, 2.3),
            stiffness_scale: 4.0,
            strength_scale: 4.0,
            mass: 200.0,
        }),
    }
    .build()
    .expect("box frame");
    let tilt = Quaternion::new(Vec3::new(0.05, 0.26, 0.1), 1.0).normalize();
    def.place(tilt, Vec3::new(0.0, 2.6, 0.0));
    def.set_motion(
        Vec3::new(2.0, -8.0, 12.0),
        Vec3::new(0.5, 1.0, -0.3),
        Vec3::new(0.0, 2.6, 0.0),
    );
    let config = SolverConfig {
        substeps,
        ..SolverConfig::default()
    };
    NodeBeamFrame::new(&def, config).expect("frame")
}

/// Times `steps` steps of the crash from its start, best and slowest-step values over `runs` runs.
fn bench(cells: [u32; 3], counts: (usize, usize), steps: usize, runs: usize) {
    let planes = [ContactPlane {
        normal: Vec3::Y,
        offset: 0.0,
        friction: 0.7,
    }];
    let input = StepInput {
        dt: DT,
        gravity: Vec3::new(0.0, -9.81, 0.0),
        planes: &planes,
    };
    for substeps in [8_u8, 4, 2, 1] {
        let mut best = f64::INFINITY;
        let mut slowest = f64::INFINITY;
        let mut digest = 0;
        let mut band = 0;
        for _ in 0..runs {
            let mut frame = bench_frame(cells, substeps);
            assert_eq!((frame.node_count(), frame.beam_count()), counts);
            band = frame.solver_band();
            let mut total = 0.0;
            let mut worst = 0.0_f64;
            for _ in 0..steps {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "a wall-clock benchmark; the timing never feeds the simulation"
                )]
                let start = Instant::now();
                frame.step(&input);
                let micros = start.elapsed().as_secs_f64() * 1.0e6;
                total += micros;
                worst = det_max_f64(worst, micros);
            }
            best = det_min_f64(best, total / steps as f64);
            // The slowest step of a run holds scheduler noise; the least of them over the runs is
            // the closest to the solver's own worst step.
            slowest = det_min_f64(slowest, worst);
            digest = frame.digest();
        }
        println!(
            "node_beam {} nodes {} beams, half-band {band}, {substeps} substeps: mean {best:.1} us, slowest step {slowest:.1} us (1/60 s step, best of {runs} runs of {steps} steps, crash onto the ground then rest), digest {digest:016x}",
            counts.0, counts.1
        );
    }
}

#[test]
#[ignore = "benchmark: run in release with --ignored --nocapture"]
fn bench_node_beam_72_nodes_404_beams() {
    bench([3, 2, 5], (72, 404), 1200, 5);
}

#[test]
#[ignore = "benchmark: run in release with --ignored --nocapture"]
fn bench_node_beam_256_nodes_long() {
    bench([3, 3, 15], (256, 1632), 600, 3);
}

#[test]
#[ignore = "benchmark: run in release with --ignored --nocapture"]
fn bench_node_beam_256_nodes_flat() {
    bench([7, 3, 7], (256, 1704), 600, 3);
}
