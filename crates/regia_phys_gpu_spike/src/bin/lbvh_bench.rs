// SPDX-License-Identifier: MPL-2.0
//! Time the LBVH spike. Arguments are body counts; the default is 10000 100000 500000.
//!
//! Prints the host, the ICD env, the adapter wgpu opened, and milliseconds per stage.
//! Pair readback is not included. A mismatch against the CPU tree is printed and exits 1
//! after the timings.

use regia_phys_gpu_spike::gpu::{GpuBroadphase, STAGE_NAMES, TimingSource};
use regia_phys_gpu_spike::{overlapping_pairs, scattered, tree_depth};

fn main() {
    if let Err(err) = run() {
        eprintln!("lbvh_bench: {err}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!("lbvh_bench [N ...]");
        println!("default: 10000 100000 500000");
        return Ok(());
    }
    let counts = if args.is_empty() {
        vec![10_000u32, 100_000, 500_000]
    } else {
        args.iter()
            .map(|arg| {
                arg.parse::<u32>()
                    .map_err(|err| format!("bad count {arg}: {err}"))
            })
            .collect::<Result<Vec<_>, _>>()?
    };
    let gpu = GpuBroadphase::open().map_err(|err| err.to_string())?;
    println!("host: {}", hostname());
    println!(
        "vk_icd: {}",
        std::env::var("VK_ICD_FILENAMES").unwrap_or_default()
    );
    println!(
        "REGIA_GPU_INDEX: {}",
        std::env::var("REGIA_GPU_INDEX").unwrap_or_default()
    );
    println!("selection: {}", gpu.selection_line());
    println!("device: {}", gpu.adapter_line());
    println!("timing: {}", timing_name(gpu.timing_source()));
    for adapter in regia_render::list_adapters() {
        println!("adapter {adapter}");
    }
    let mut matched = true;
    for n in counts {
        if !bench_one(&gpu, n)? {
            matched = false;
        }
    }
    if !matched {
        return Err("pair list did not match the CPU tree, or an overflow flag was set".to_string());
    }
    Ok(())
}

fn bench_one(gpu: &GpuBroadphase, n: u32) -> Result<bool, String> {
    let bodies = scattered(n as usize, 1);
    let dt = std::env::var("LBVH_DT")
        .ok()
        .and_then(|text| text.parse::<f32>().ok())
        .unwrap_or(1.0 / 60.0);
    println!("dt={dt}");
    let _ = std::io::Write::flush(&mut std::io::stdout());
    let prepared = gpu.prepare(&bodies, dt).map_err(|err| err.to_string())?;
    let depth = tree_depth(&bodies, dt).map_err(|err| err.to_string())?;
    let want = overlapping_pairs(&bodies, dt).map_err(|err| err.to_string())?;
    let warmup = gpu.execute(&prepared).map_err(|err| err.to_string())?;
    let same = warmup.pairs == want;
    println!(
        "n={n} depth={depth} gpu_pairs={} cpu_pairs={} match={same} stack={} pair_overflow={} refit={}",
        warmup.pairs.len(),
        want.len(),
        u32::from(warmup.stack_overflow),
        u32::from(warmup.pair_overflow),
        u32::from(warmup.refit_incomplete),
    );
    let mut samples = [[0.0f32; 5]; 3];
    let mut flags_clear = !warmup.stack_overflow && !warmup.pair_overflow && !warmup.refit_incomplete;
    for (frame, sample) in samples.iter_mut().enumerate() {
        let run = gpu.execute(&prepared).map_err(|err| err.to_string())?;
        *sample = run.stages.ms;
        flags_clear = flags_clear && !run.stack_overflow && !run.pair_overflow && !run.refit_incomplete;
        print_stages(n, &format!("frame={frame}"), run.stages.source, run.stages.ms);
        println!(
            "n={n} frame={frame} stack={} pair_overflow={} refit={}",
            u32::from(run.stack_overflow),
            u32::from(run.pair_overflow),
            u32::from(run.refit_incomplete),
        );
    }
    let mut median = [0.0f32; 5];
    for stage in 0..5 {
        let mut column = [samples[0][stage], samples[1][stage], samples[2][stage]];
        column.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        median[stage] = column[1];
    }
    print_stages(n, "median", gpu.timing_source(), median);
    Ok(same && flags_clear)
}

fn print_stages(n: u32, label: &str, source: TimingSource, ms: [f32; 5]) {
    let total = ms.iter().sum::<f32>();
    print!("n={n} {label} source={} ", timing_name(source));
    for (name, time) in STAGE_NAMES.iter().zip(ms) {
        print!("{name}={time:.4} ");
    }
    println!("total={total:.4}");
    let _ = std::io::Write::flush(&mut std::io::stdout());
}

fn timing_name(source: TimingSource) -> &'static str {
    match source {
        TimingSource::GpuTimestamp => "gpu_timestamp",
        TimingSource::CpuElapsed => "cpu_elapsed",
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
