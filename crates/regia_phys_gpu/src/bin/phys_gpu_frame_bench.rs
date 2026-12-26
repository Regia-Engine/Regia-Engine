// SPDX-License-Identifier: MPL-2.0
//! Full tier-1 GPU physics frame benchmark binary (`docs/specs/146-gpu-physics.md` § 2, § 4, § 9;
//! ADR-15690, ADR-15786).
//!
//! Arguments: `[--iters K] [--substeps S] [--colors C] [N ...]` (default `N = 10000 100000`,
//! `substeps = 2`, `iters = DEFAULT_SOLVER_ITERATIONS`, `colors = 32`).
//!
//! Uses the spike checksum scene (`spike_scattered_soa(N, 1, 1/60)`, ~8 overlaps/body: 406,839
//! broadphase pairs at `N = 100_000`), re-uploading initial poses between warmup and each timed
//! frame (outside the GPU timestamp encoder) so every timed frame runs at the exact spike density.
//! No readback occurs on the timed path; GPU timestamps report the median of 3 frames after 1
//! warmup, followed by one post-timing diagnostic readback.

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
    let mut counts = Vec::new();

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                println!("phys_gpu_frame_bench [--iters K] [--substeps S] [--colors C] [N ...]");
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
    println!("config: dt={dt} substeps={substeps} iterations={iters} max_gs_colors={max_colors}");

    let cfg = BenchConfig {
        dt,
        substeps,
        iters,
        max_colors,
    };
    let mut all_ok = true;
    for n in counts {
        if !bench_one(&device, &bp_pipe, &ns_pipe, n, cfg)? {
            all_ok = false;
        }
    }
    if !all_ok {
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
}

fn bench_one(
    device: &GpuPhysicsDevice,
    bp_pipe: &GpuBroadphasePipeline,
    ns_pipe: &GpuNarrowSolvePipeline,
    n: u32,
    cfg: BenchConfig,
) -> Result<bool, String> {
    let BenchConfig {
        dt,
        substeps,
        iters,
        max_colors,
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
    ns_pipe.upload_slot_body_keys(device, &host, &ns);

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

    let warmup = run_frame(0)?;
    print_times(n, "warmup", warmup);

    let mut samples = [warmup; 3];
    for (idx, sample) in samples.iter_mut().enumerate() {
        *sample = run_frame((idx + 1) as u64)?;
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
    Ok(rb.broadphase_flags.is_trusted() && !rb.manifold_overflow)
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
