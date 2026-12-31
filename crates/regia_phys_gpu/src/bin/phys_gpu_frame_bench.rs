// SPDX-License-Identifier: MPL-2.0
//! Full tier-1 GPU physics frame benchmark binary (`docs/specs/146-gpu-physics.md` § 2, § 4, § 9;
//! ADR-15690, ADR-15786).
//!
//! Arguments: `[--iters K] [--substeps S] [--colors C] [--warmup W] [--budget-ms B] [--find-max]
//! [N ...]` (default `N = 10000 100000`, `substeps = 2`, `iters = DEFAULT_SOLVER_ITERATIONS`,
//! `colors = 32`, one warmup frame).
//!
//! `--budget-ms B` prints `HOLDS` or `MISSES` per count. `--find-max` needs a budget: when the
//! largest requested count misses, it bisects between the largest count that holds and the smallest
//! that misses, in steps of 1,000 bodies, and prints the largest count that holds. A missed budget
//! is a result, not a failure, so the exit code stays 0.
//! Set `REGIA_BENCH_REVISION` to the source revision of the binary; it is printed with the results.
//!
//! Uses the spike checksum scene (`spike_scattered_soa(N, 1, 1/60)`, ~8 overlaps/body: 406,839
//! broadphase pairs at `N = 100_000`), re-uploading initial poses between warmup and each timed
//! frame (outside the GPU timestamp encoder) so every timed frame runs at the exact spike density.
//! No readback occurs on the timed path; GPU timestamps report the median of 3 frames after the
//! warmup frames, followed by one post-timing diagnostic readback.

use regia_phys_gpu::broadphase::gpu::GpuBroadphasePipeline;
use regia_phys_gpu::gpu::GpuPhysicsDevice;
use regia_phys_gpu::narrow_solve::gpu::{
    FullFrameDispatchParams, FullFrameGpuTargets, GpuNarrowSolvePipeline,
};
use regia_phys_gpu::{
    BroadphaseConfig, DEFAULT_SOLVER_ITERATIONS, FullFrameTimes, IntegrateStepParams, SolverConfig,
    SolverTimingSource, center_bounds_from_positions, spike_scattered_soa,
};

fn main() {
    if let Err(err) = run() {
        eprintln!("phys_gpu_frame_bench: {err}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let mut args = std::env::args().skip(1).peekable();
    let mut iters = DEFAULT_SOLVER_ITERATIONS;
    let mut substeps = 2u32;
    let mut max_colors = 32u32;
    let mut warmup_frames = 1u32;
    let mut budget_ms: Option<f32> = None;
    let mut find_max = false;
    let mut counts = Vec::new();

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                println!(
                    "phys_gpu_frame_bench [--iters K] [--substeps S] [--colors C] [--warmup W] [--budget-ms B] [--find-max] [N ...]"
                );
                println!(
                    "default: --iters {DEFAULT_SOLVER_ITERATIONS} --substeps 2 --colors 32 10000 100000"
                );
                return Ok(());
            }
            "--iters" => {
                let v = args.next().ok_or("--iters requires a value")?;
                iters = v.parse::<u32>().map_err(|e| format!("bad --iters {v}: {e}"))?;
            }
            "--substeps" => {
                let v = args.next().ok_or("--substeps requires a value")?;
                substeps = v.parse::<u32>().map_err(|e| format!("bad --substeps {v}: {e}"))?;
            }
            "--colors" => {
                let v = args.next().ok_or("--colors requires a value")?;
                max_colors = v.parse::<u32>().map_err(|e| format!("bad --colors {v}: {e}"))?;
            }
            "--warmup" => {
                let v = args.next().ok_or("--warmup requires a value")?;
                warmup_frames = v
                    .parse::<u32>()
                    .map_err(|e| format!("bad --warmup {v}: {e}"))?
                    .max(1);
            }
            "--budget-ms" => {
                let v = args.next().ok_or("--budget-ms requires a value")?;
                let ms = v
                    .parse::<f32>()
                    .map_err(|e| format!("bad --budget-ms {v}: {e}"))?;
                if !ms.is_finite() || ms <= 0.0 {
                    return Err(format!("bad --budget-ms {v}: must be a positive number"));
                }
                budget_ms = Some(ms);
            }
            "--find-max" => find_max = true,
            other => {
                let n = other
                    .parse::<u32>()
                    .map_err(|e| format!("bad count {other}: {e}"))?;
                counts.push(n);
            }
        }
    }
    if counts.is_empty() {
        counts = vec![10_000, 100_000];
    }
    if find_max && budget_ms.is_none() {
        return Err("--find-max requires --budget-ms".to_string());
    }

    let dt = 1.0_f32 / 60.0_f32;
    let device = GpuPhysicsDevice::open().map_err(|e| e.to_string())?;
    let bp_pipe = GpuBroadphasePipeline::new(&device).map_err(|e| e.to_string())?;
    let ns_pipe = GpuNarrowSolvePipeline::new(&device).map_err(|e| e.to_string())?;

    println!("host: {}", hostname());
    println!(
        "vk_icd: {}",
        std::env::var("VK_ICD_FILENAMES").unwrap_or_default()
    );
    println!(
        "REGIA_GPU_INDEX: {}",
        std::env::var("REGIA_GPU_INDEX").unwrap_or_default()
    );
    println!("selection: {}", device.selection_line());
    println!("device: {}", device.adapter_line());
    println!("timing: {}", timing_name(ns_pipe.timing_source()));
    println!(
        "limits: storage_budget={} max_bodies_cap={}",
        device.storage_buffer_budget(),
        device.max_bodies_cap()
    );
    println!(
        "os: {} {} revision: {}",
        std::env::consts::OS,
        std::env::consts::ARCH,
        std::env::var("REGIA_BENCH_REVISION").unwrap_or_else(|_| "unset".to_string())
    );
    println!("config: dt={dt} substeps={substeps} iterations={iters} max_gs_colors={max_colors}");

    let cfg = BenchConfig {
        dt,
        substeps,
        iters,
        max_colors,
        warmup_frames,
    };
    let mut verdicts = Verdicts::default();
    let measure = |n: u32, verdicts: &mut Verdicts| -> Result<(), String> {
        let result = bench_one(&device, &bp_pipe, &ns_pipe, n, cfg)?;
        verdicts.record(n, &result, budget_ms);
        Ok(())
    };
    for n in counts {
        measure(n, &mut verdicts)?;
    }
    if find_max {
        while let Some(n) = verdicts.next_probe() {
            measure(n, &mut verdicts)?;
        }
        let settings = format!("substeps={substeps} max_gs_colors={max_colors} iterations={iters}");
        match verdicts.held {
            Some((n, ms)) => println!(
                "max_bodies_within_budget={n} total_ms={ms:.4} {settings} pipeline={:?}",
                device.bound_pipeline_variant()
            ),
            None => println!("max_bodies_within_budget=none {settings}"),
        }
    }
    if verdicts.overflowed {
        return Err("broadphase flag or manifold overflow detected".to_string());
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct BenchConfig {
    dt: f32,
    substeps: u32,
    iters: u32,
    max_colors: u32,
    warmup_frames: u32,
}

/// Step of the `--find-max` search in bodies.
const SEARCH_STEP: u32 = 1_000;

/// Budget verdicts collected over the measured counts.
#[derive(Default)]
struct Verdicts {
    /// Largest count that held the budget below every miss, with its time.
    held: Option<(u32, f32)>,
    /// Smallest count that missed the budget.
    missed: Option<u32>,
    /// True once any frame overflowed a broadphase or manifold buffer.
    overflowed: bool,
}

impl Verdicts {
    fn record(&mut self, n: u32, result: &BenchResult, budget_ms: Option<f32>) {
        self.overflowed |= !result.trusted;
        let Some(budget) = budget_ms else {
            return;
        };
        // An overflowed frame skipped work, so its time proves nothing.
        let holds = result.trusted && result.total_ms > 0.0 && result.total_ms <= budget;
        println!(
            "n={n} budget_ms={budget} total_ms={:.4} trusted={} {}",
            result.total_ms,
            result.trusted,
            if holds { "HOLDS" } else { "MISSES" }
        );
        if holds {
            if self.held.is_none_or(|(best, _)| n > best) {
                self.held = Some((n, result.total_ms));
            }
        } else {
            self.missed = Some(self.missed.map_or(n, |m| m.min(n)));
        }
        // A larger count that held beside a smaller one that missed is noise: keep the safe side.
        if let (Some((best, _)), Some(miss)) = (self.held, self.missed)
            && best >= miss
        {
            self.held = None;
        }
    }

    /// Next count to measure, or `None` once the bracket is one step wide or nothing missed.
    fn next_probe(&self) -> Option<u32> {
        let low = self.held.map_or(0, |(n, _)| n) / SEARCH_STEP;
        let high = self.missed? / SEARCH_STEP;
        (high > low + 1).then(|| (low + high) / 2 * SEARCH_STEP)
    }
}

struct BenchResult {
    /// Median GPU time of one full frame.
    total_ms: f32,
    /// False when the broadphase or a manifold buffer overflowed.
    trusted: bool,
}

fn bench_one(
    device: &GpuPhysicsDevice,
    bp_pipe: &GpuBroadphasePipeline,
    ns_pipe: &GpuNarrowSolvePipeline,
    n: u32,
    cfg: BenchConfig,
) -> Result<BenchResult, String> {
    let BenchConfig {
        dt,
        substeps,
        iters,
        max_colors,
        warmup_frames,
    } = cfg;
    let host = spike_scattered_soa(n as usize, 1, dt);
    let bounds = center_bounds_from_positions(&host.position);
    let bp_cfg = BroadphaseConfig::default();
    let solver_cfg = SolverConfig {
        iterations: iters,
        max_gs_colors: max_colors,
        ..SolverConfig::default()
    };

    let mut bodies = device.allocate_buffers(n, 0).map_err(|e| e.to_string())?;
    let static_bvh = bp_pipe.allocate_empty_static(device).map_err(|e| e.to_string())?;
    let static_prims = ns_pipe
        .allocate_empty_static_prims(device)
        .map_err(|e| e.to_string())?;
    let max_pairs = bp_cfg.effective_max_pairs(n);
    let max_static = bp_cfg.effective_max_static_pairs(n);
    let mut bp = bp_pipe
        .allocate_buffers(device, &bodies, &static_bvh, max_pairs, max_static)
        .map_err(|e| e.to_string())?;
    let max_manifolds = solver_cfg.effective_max_manifolds(max_pairs, 64);
    let max_impulses = solver_cfg.effective_max_impulses(n);
    let mut ns = ns_pipe
        .allocate_buffers(device, &bodies, &bp, &static_prims, max_manifolds, max_impulses)
        .map_err(|e| e.to_string())?;
    ns_pipe.upload_slot_body_keys(device, &host, &mut ns);

    let int_params = IntegrateStepParams {
        h: dt / (substeps as f32),
        inv_dt: 1.0 / dt,
        gravity: [0.0, -10.0, 0.0],
        max_linear_speed: 400.0,
    };

    let mut run_frame = |frame_idx: u64| -> Result<FullFrameTimes, String> {
        // Restore exact initial spike scene poses/velocities before each frame (outside timestamps)
        // so every measured frame runs at full spike overlap density (406,839 pairs at 100k).
        device.upload_all(&host, &mut bodies).map_err(|e| e.to_string())?;
        ns_pipe
            .dispatch_full_frame_timed(
                device,
                FullFrameGpuTargets {
                    bp_pipe,
                    bodies: &bodies,
                    bp: &mut bp,
                    static_bvh: &static_bvh,
                    static_prims: &static_prims,
                    ns: &mut ns,
                },
                FullFrameDispatchParams {
                    active_bodies: n,
                    dt,
                    substeps,
                    integrate: int_params,
                    time_to_sleep: 0.5,
                    world_enable_sleep: true,
                    scene_bounds: bounds,
                    has_convex: false,
                    frame: frame_idx,
                    broadphase: bp_cfg,
                    solver: solver_cfg,
                },
            )
            .map_err(|e| e.to_string())
    };

    let mut warmup = run_frame(0)?;
    for idx in 1..warmup_frames {
        warmup = run_frame(u64::from(idx))?;
    }
    print_times(n, "warmup", warmup);

    let mut samples = [warmup; 3];
    for (idx, sample) in samples.iter_mut().enumerate() {
        *sample = run_frame(u64::from(warmup_frames) + idx as u64)?;
        print_times(n, &format!("frame={idx}"), *sample);
    }

    let median = FullFrameTimes {
        integrate_ms: median3(
            samples[0].integrate_ms,
            samples[1].integrate_ms,
            samples[2].integrate_ms,
        ),
        broadphase_ms: median3(
            samples[0].broadphase_ms,
            samples[1].broadphase_ms,
            samples[2].broadphase_ms,
        ),
        narrowphase_ms: median3(
            samples[0].narrowphase_ms,
            samples[1].narrowphase_ms,
            samples[2].narrowphase_ms,
        ),
        color_ms: median3(samples[0].color_ms, samples[1].color_ms, samples[2].color_ms),
        solve_ms: median3(samples[0].solve_ms, samples[1].solve_ms, samples[2].solve_ms),
        sleep_ms: median3(samples[0].sleep_ms, samples[1].sleep_ms, samples[2].sleep_ms),
        source: samples[0].source,
    };
    print_times(n, "median", median);

    // Post-timing diagnostic readback (excluded from GPU timestamps).
    let rb = ns_pipe
        .readback(device, &bodies, &ns, n, max_colors)
        .map_err(|e| e.to_string())?;
    let bp_rb = bp_pipe
        .readback(
            device,
            &bp,
            n,
            regia_phys_gpu::BroadphaseStageTimes::zero(regia_phys_gpu::BroadphaseTimingSource::GpuTimestamp),
        )
        .map_err(|e| e.to_string())?;
    println!(
        "n={n} diag last_substep_pairs={} manifolds={} colors_used={} jacobi_overflow={} bp_flags={} mf_overflow={}",
        bp_rb.raw_pair_count,
        rb.raw_manifold_count,
        rb.colors_used,
        rb.jacobi_contact_count,
        rb.broadphase_flags.bits(),
        u32::from(rb.manifold_overflow),
    );
    let _ = std::io::Write::flush(&mut std::io::stdout());
    Ok(BenchResult {
        total_ms: median.total_ms(),
        trusted: rb.broadphase_flags.is_trusted() && !rb.manifold_overflow,
    })
}

fn median3(a: f32, b: f32, c: f32) -> f32 {
    let mut v = [a, b, c];
    v.sort_by(f32::total_cmp);
    v[1]
}

fn print_times(n: u32, label: &str, t: FullFrameTimes) {
    println!(
        "n={n} {label} source={} integrate={:.4} broadphase={:.4} narrowphase={:.4} color={:.4} solve={:.4} sleep={:.4} narrow+color+solve={:.4} integrate+sleep={:.4} total={:.4}",
        timing_name(t.source),
        t.integrate_ms,
        t.broadphase_ms,
        t.narrowphase_ms,
        t.color_ms,
        t.solve_ms,
        t.sleep_ms,
        t.narrow_and_solve_ms(),
        t.integrate_and_sleep_ms(),
        t.total_ms(),
    );
    let _ = std::io::Write::flush(&mut std::io::stdout());
}

fn timing_name(source: SolverTimingSource) -> &'static str {
    match source {
        SolverTimingSource::GpuTimestamp => "gpu_timestamp",
        SolverTimingSource::CpuElapsed => "cpu_elapsed",
    }
}

fn hostname() -> String {
    if let Ok(text) = std::fs::read_to_string("/etc/hostname") {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "unknown".to_string())
}
