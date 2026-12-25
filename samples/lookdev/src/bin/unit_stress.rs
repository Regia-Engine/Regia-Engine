// SPDX-License-Identifier: MIT-0
//! `unit_stress`: render CPU time of many moving units that share a few meshes
//! (`lookdev::unit_stress`).
//!
//! ```text
//! cargo build --release -p lookdev --bin unit_stress
//! target/release/unit_stress [--units 200,400,800] [--runs 5] [--size 1920x1080]
//!     [--warmup 90] [--frames 240] [--keys stable|zero|shared] [--no-spans] [--all-spans]
//!     [--png FILE]
//! ```
//!
//! Prints one row per run, then the medians over the runs: `render_into`, its recording and
//! submit parts, the GPU frame, mesh uploads per frame, and the main spans.

use std::path::PathBuf;
use std::process::ExitCode;

use lookdev::LookdevError;
use lookdev::unit_stress::{KeyMode, UnitStressOptions, UnitStressReport, run};
use lookdev::vis_stress::median;

/// Spans the summary prints.
const SPANS: [&str; 15] = [
    "frame_setup",
    "draw_list",
    "mesh_upload",
    "stream_materials",
    "shadow_plan",
    "shadow_caster_lists",
    "instance_lists",
    "frame_bindings",
    "shadow_passes",
    "gpu_cull",
    "depth_prepass",
    "forward_pass",
    "velocity",
    "finish_segment",
    "submit",
];

fn value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .map(String::as_str)
}

fn parsed<T: std::str::FromStr>(args: &[String], flag: &str, default: T) -> Result<T, LookdevError> {
    match value(args, flag) {
        Some(v) => v
            .parse()
            .map_err(|_| LookdevError::Config(format!("{flag}: cannot read `{v}`"))),
        None => Ok(default),
    }
}

fn main_inner(args: &[String]) -> Result<(), LookdevError> {
    let flag = |name: &str| args.iter().any(|a| a == name);
    let mut options = UnitStressOptions::default();
    options.warmup = parsed(args, "--warmup", options.warmup)?;
    options.frames = parsed(args, "--frames", options.frames)?;
    let runs: usize = parsed(args, "--runs", 5)?;
    if let Some(v) = value(args, "--size") {
        options.size = v
            .split_once('x')
            .and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)))
            .ok_or_else(|| LookdevError::Config(format!("--size: cannot read `{v}`")))?;
    }
    if let Some(v) = value(args, "--keys") {
        options.keys =
            KeyMode::parse(v).ok_or_else(|| LookdevError::Config(format!("--keys: unknown mode `{v}`")))?;
    }
    let units = value(args, "--units")
        .unwrap_or("200,400,800")
        .split(',')
        .map(|v| {
            v.parse::<u32>()
                .map_err(|_| LookdevError::Config(format!("--units: cannot read `{v}`")))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let systems = if flag("--no-spans") {
        None
    } else {
        lookdev::spans::install_systems()
    };
    let device = regia_render::RenderDevice::headless()?;
    println!("adapter {}", device.adapter.get_info().name);
    for units in units {
        options.units = units;
        let mut reports: Vec<UnitStressReport> = Vec::with_capacity(runs);
        for index in 0..runs {
            options.png = value(args, "--png").filter(|_| index == 0).map(|path| {
                let path = PathBuf::from(path);
                let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned());
                path.with_file_name(format!("{}-{units}.png", stem.unwrap_or_default()))
            });
            let report = run(&device, &options, systems.as_ref())?;
            println!(
                "  run {index}: {units} units, {} meshes: total {:.3} (p95 {:.3}) encode {:.3} submit {:.3} \
                 gpu {:.3} ms, {:.2} uploads/frame, image {:016x}",
                report.meshes,
                report.total_ms,
                report.total_p95_ms,
                report.encode_ms,
                report.submit_ms,
                report.gpu_ms,
                report.uploads_per_frame,
                report.image_hash,
            );
            reports.push(report);
        }
        let over =
            |pick: &dyn Fn(&UnitStressReport) -> f32| median(&reports.iter().map(pick).collect::<Vec<_>>());
        println!(
            "{units} units: total {:.3} encode {:.3} submit {:.3} gpu {:.3} ms",
            over(&|r| r.total_ms),
            over(&|r| r.encode_ms),
            over(&|r| r.submit_ms),
            over(&|r| r.gpu_ms),
        );
        if systems.is_some() {
            for span in SPANS {
                println!("    {span:<22} {:>8.3} ms", over(&|r| r.span_ms(span)));
            }
        }
        if let Some(last) = reports.last() {
            println!("    {:?}", last.draws);
            println!("    {}", last.counts);
            if flag("--all-spans") {
                for (chain, ms) in last.spans.iter().filter(|(_, ms)| **ms >= 0.01) {
                    println!("    {ms:>8.3} {chain}");
                }
            }
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match main_inner(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("unit_stress: {err}");
            ExitCode::FAILURE
        }
    }
}
