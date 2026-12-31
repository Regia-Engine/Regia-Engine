// SPDX-License-Identifier: MPL-2.0
//! Overhead and speedup of the ordered parallel map (ADR-16119).
//!
//! Runs a float-heavy pure kernel over 1k, 10k and 100k items: a plain serial loop, the ordered
//! map on the calling thread (`ChunkWorkers::Serial`: chunking plus the per-chunk FTZ/DAZ guard),
//! and the ordered map on 4, 8 and 16-thread pools. Prints the median of several runs per row and
//! checks every run's bits against the serial loop.
//!
//! `cargo run --release -p regia_detsim --example ordered_par_bench`

use std::hint::black_box;
use std::time::Duration;

use regia_detsim::math;
use regia_detsim::par::{ChunkSize, ChunkWorkers, OrderedPar};

const CHUNK: usize = 256;
const RUNS: usize = 31;

fn kernel(i: usize, x: &f32) -> f32 {
    let t = math::sin(*x * 0.37 + (i % 1024) as f32 * 1.0e-3);
    let c = math::cos(*x * 1.3);
    let sub = f32::MIN_POSITIVE * (0.25 + 0.5 * t * t) * (0.5 + 0.25 * c);
    let smooth = math::sqrt(*x * *x + 1.0) / (1.5 + c);
    sub * 1.0e30 + smooth * t + math::exp(-(*x * *x)) * 0.125
}

#[expect(
    clippy::disallowed_methods,
    reason = "ADR-16119: the bench measures wall time on the host; it is never sim code"
)]
fn time<R>(mut body: impl FnMut() -> R) -> (Duration, R) {
    // One warm-up run, whose output is the one returned and checked.
    let out = black_box(body());
    let mut samples = Vec::with_capacity(RUNS);
    for _ in 0..RUNS {
        let start = std::time::Instant::now();
        black_box(body());
        samples.push(start.elapsed());
    }
    samples.sort();
    (samples[RUNS / 2], out)
}

fn main() {
    regia_detsim::fpu::ensure_default_fp_env();
    let Some(chunk) = ChunkSize::new(CHUNK) else {
        return;
    };
    let pools: Vec<(usize, bevy_tasks::TaskPool)> = [4, 8, 16]
        .into_iter()
        .map(|n| (n, bevy_tasks::TaskPoolBuilder::new().num_threads(n).build()))
        .collect();
    println!("items | serial loop | ordered serial (overhead) | 4 threads | 8 threads | 16 threads");
    for len in [1_000, 10_000, 100_000] {
        let items: Vec<f32> = (0..len)
            .map(|i| ((i as u32).wrapping_mul(2_654_435_761) >> 8) as f32 / 2_097_152.0 - 4.0)
            .collect();
        let (serial, reference) = time(|| {
            items
                .iter()
                .enumerate()
                .map(|(i, x)| kernel(i, black_box(x)))
                .collect::<Vec<f32>>()
        });
        let reference: Vec<u32> = reference.iter().map(|v| v.to_bits()).collect();
        let exec = OrderedPar::new(chunk);
        let mut row = format!("{len} | {:.1} us", serial.as_secs_f64() * 1e6);
        let (ordered, out) = time(|| exec.with_workers(ChunkWorkers::Serial).map(&items, kernel).output);
        let same = out.iter().map(|v| v.to_bits()).eq(reference.iter().copied());
        row += &format!(
            " | {:.1} us ({:+.1} %){}",
            ordered.as_secs_f64() * 1e6,
            (ordered.as_secs_f64() / serial.as_secs_f64() - 1.0) * 100.0,
            if same { "" } else { " BITS DIFFER" }
        );
        for (_, pool) in &pools {
            let (pooled, out) = time(|| {
                exec.with_workers(ChunkWorkers::Pool(pool))
                    .map(&items, kernel)
                    .output
            });
            let same = out.iter().map(|v| v.to_bits()).eq(reference.iter().copied());
            row += &format!(
                " | {:.1} us ({:.2}x){}",
                pooled.as_secs_f64() * 1e6,
                serial.as_secs_f64() / pooled.as_secs_f64(),
                if same { "" } else { " BITS DIFFER" }
            );
        }
        println!("{row}");
    }
}
