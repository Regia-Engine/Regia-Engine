// SPDX-License-Identifier: MPL-2.0
//! Tier-1 GPU LBVH broadphase benchmark binary (spec 146 § 4 item 2, § 9, § 10; ADR-15690).
//!
//! Arguments: `[N ...]` (default: `10000 100000 500000`). Uses the spike checksum scene
//! (`scattered(N, 1)` integrated at `dt = 1/60` unless `LBVH_DT` is set), no static mesh,
//! GPU timestamps (median of 3 frames after 1 warmup, readback excluded), and verifies the final
//! pair list against the CPU exact sweep oracle.

use regia_phys_gpu::broadphase::gpu::{BroadphaseDispatchParams, GpuBroadphasePipeline};
use regia_phys_gpu::gpu::GpuPhysicsDevice;
use regia_phys_gpu::{
    BROADPHASE_STAGE_NAMES, BroadphaseConfig, BroadphaseTimingSource, center_bounds_from_positions,
    compute_soa_aabbs, cpu_lbvh_broadphase, spike_scattered_soa, sweep_pairs,
};

fn main() {
    if let Err(err) = run() {
        eprintln!("phys_gpu_broadphase_bench: {err}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("phys_gpu_broadphase_bench [N ...]");
        println!("default: 10000 100000 500000");
        return Ok(());
    }
    let counts = if args.is_empty() {
        vec![10_000u32, 100_000, 500_000]
    } else {
        args.iter()
            .map(|a| a.parse::<u32>().map_err(|e| format!("bad count {a}: {e}")))
            .collect::<Result<Vec<_>, _>>()?
    };
    let dt = std::env::var("LBVH_DT")
        .ok()
        .and_then(|text| text.parse::<f32>().ok())
        .unwrap_or(1.0_f32 / 60.0_f32);

    let device = GpuPhysicsDevice::open().map_err(|e| e.to_string())?;
    let pipe = GpuBroadphasePipeline::new(&device).map_err(|e| e.to_string())?;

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
    println!("timing: {}", timing_name(pipe.timing_source()));
    println!(
        "limits: storage_budget={} max_bodies_cap={}",
        device.storage_buffer_budget(),
        device.max_bodies_cap()
    );
    println!("dt={dt}");

    let mut all_ok = true;
    for n in counts {
        if !bench_one(&device, &pipe, n, dt)? {
            all_ok = false;
        }
    }
    if !all_ok {
        return Err("pair list mismatch or broadphase flag set".to_string());
    }
    Ok(())
}

fn bench_one(
    device: &GpuPhysicsDevice,
    pipe: &GpuBroadphasePipeline,
    n: u32,
    dt: f32,
) -> Result<bool, String> {
    let host = spike_scattered_soa(n as usize, 1, dt);
    let bounds = center_bounds_from_positions(&host.position);
    let config = BroadphaseConfig::default();

    let mut bodies = device.allocate_buffers(n, 0).map_err(|e| e.to_string())?;
    device.upload_all(&host, &mut bodies).map_err(|e| e.to_string())?;
    let static_bvh = pipe.allocate_empty_static(device).map_err(|e| e.to_string())?;
    let max_pairs = config.effective_max_pairs(n);
    let max_static = config.effective_max_static_pairs(n);
    let mut bp = pipe
        .allocate_buffers(device, &bodies, &static_bvh, max_pairs, max_static)
        .map_err(|e| e.to_string())?;

    let dispatch_params = BroadphaseDispatchParams {
        active_bodies: n,
        scene_bounds: bounds,
        config,
    };

    // 1 warmup frame (excluded from median). Run before CPU verification so the GPU stays active.
    let warmup = pipe
        .dispatch_timed(device, &bodies, &static_bvh, &mut bp, dispatch_params)
        .map_err(|e| e.to_string())?;
    print_stages(n, "warmup", warmup.stages.source, warmup.stages.ms);

    // 3 timed frames (no pair readback inside timing loop).
    let mut samples = [[0.0_f32; 5]; 3];
    let mut source = warmup.stages.source;
    for (frame, sample) in samples.iter_mut().enumerate() {
        let step = pipe
            .dispatch_timed(device, &bodies, &static_bvh, &mut bp, dispatch_params)
            .map_err(|e| e.to_string())?;
        source = step.stages.source;
        *sample = step.stages.ms;
        print_stages(n, &format!("frame={frame}"), source, step.stages.ms);
    }

    let mut median = [0.0_f32; 5];
    for (stage, out) in median.iter_mut().enumerate() {
        let mut col = [samples[0][stage], samples[1][stage], samples[2][stage]];
        col.sort_by(f32::total_cmp);
        *out = col[1];
    }
    print_stages(n, "median", source, median);

    // Post-timing readback and CPU oracle verification (excluded from GPU timestamps).
    let rb = pipe
        .readback(device, &bp, n, warmup.stages)
        .map_err(|e| e.to_string())?;
    let aabbs = compute_soa_aabbs(&host);
    let want = sweep_pairs(&aabbs);
    let cpu_depth = cpu_lbvh_broadphase(&host, config).depth;
    let same = rb.pairs == want;
    let flags_clear = rb.flags.is_trusted() && rb.root_ready;
    println!(
        "n={n} depth={cpu_depth} gpu_pairs={} cpu_pairs={} match={same} root_ready={} stack={} pair_overflow={} refit={}",
        rb.pairs.len(),
        want.len(),
        u32::from(rb.root_ready),
        u32::from(rb.flags.stack_overflow()),
        u32::from(rb.flags.pair_overflow()),
        u32::from(rb.flags.refit_incomplete()),
    );
    let _ = std::io::Write::flush(&mut std::io::stdout());
    Ok(same && flags_clear)
}

fn print_stages(n: u32, label: &str, source: BroadphaseTimingSource, ms: [f32; 5]) {
    let total: f32 = ms.iter().sum();
    print!("n={n} {label} source={} ", timing_name(source));
    for (name, time) in BROADPHASE_STAGE_NAMES.iter().zip(ms) {
        print!("{name}={time:.4} ");
    }
    println!("total={total:.4}");
    let _ = std::io::Write::flush(&mut std::io::stdout());
}

fn timing_name(source: BroadphaseTimingSource) -> &'static str {
    match source {
        BroadphaseTimingSource::GpuTimestamp => "gpu_timestamp",
        BroadphaseTimingSource::CpuElapsed => "cpu_elapsed",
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
