// SPDX-License-Identifier: MPL-2.0
//! Integrate + sleep benchmark binary for tier-1 GPU physics (spec 146 § 9, ADR-15690).
//!
//! Arguments: `[N ...]` (default: `100000`). Set `PHYS_GPU_SUBSTEPS=1` or `2` (default `1` and `2`
//! are both timed when unset). Reports GPU timestamps (median of 3 frames after 1 warmup),
//! excluding readback, and prints host, ICD, and adapter diagnostics.

use regia_phys_core::linalg::Vec3;
use regia_phys_core::{BodyDef, BodyType, Mode, Shape, ShapeDef, World, WorldDef};
use regia_phys_gpu::gpu::{GpuPhysicsDevice, TimingSource};
use regia_phys_gpu::{GpuPhysicsTier, PickerConfig, RequestedMode, WorldAuthority};

fn main() {
    if let Err(err) = run() {
        eprintln!("phys_gpu_core_bench: {err}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("phys_gpu_core_bench [N ...]");
        println!("default: 100000 (times both 1 substep and 2 substeps)");
        return Ok(());
    }
    let counts = if args.is_empty() {
        vec![100_000u32]
    } else {
        args.iter()
            .map(|a| a.parse::<u32>().map_err(|e| format!("bad count {a}: {e}")))
            .collect::<Result<Vec<_>, _>>()?
    };
    let substeps_list: Vec<u32> = match std::env::var("PHYS_GPU_SUBSTEPS") {
        Ok(raw) if !raw.trim().is_empty() => {
            let s = raw
                .trim()
                .parse::<u32>()
                .map_err(|e| format!("bad PHYS_GPU_SUBSTEPS={raw}: {e}"))?;
            if s == 0 {
                return Err("PHYS_GPU_SUBSTEPS must be >= 1".to_string());
            }
            vec![s]
        }
        _ => vec![1, 2],
    };

    let probe = GpuPhysicsDevice::open().map_err(|e| e.to_string())?;
    println!("host: {}", hostname());
    println!(
        "vk_icd: {}",
        std::env::var("VK_ICD_FILENAMES").unwrap_or_default()
    );
    println!(
        "REGIA_GPU_INDEX: {}",
        std::env::var("REGIA_GPU_INDEX").unwrap_or_default()
    );
    println!("selection: {}", probe.selection_line());
    println!("device: {}", probe.adapter_line());
    println!("timing: {}", timing_name(probe.timing_source()));
    println!(
        "limits: storage_budget={} max_bodies_cap={}",
        probe.storage_buffer_budget(),
        probe.max_bodies_cap()
    );
    drop(probe);

    for &n in &counts {
        for &substeps in &substeps_list {
            bench_one(n, substeps)?;
        }
    }
    Ok(())
}

fn bench_one(n: u32, substeps: u32) -> Result<(), String> {
    let dt = 1.0_f32 / 60.0_f32;
    let mut world = World::new(WorldDef {
        mode: Mode::Fast,
        gravity: Vec3::new(0.0, -10.0, 0.0),
        substeps: substeps as usize,
        ..WorldDef::default()
    });
    let device = GpuPhysicsDevice::open().map_err(|e| e.to_string())?;
    let mut tier = GpuPhysicsTier::with_gpu_device(
        WorldAuthority::for_core_world(&world),
        PickerConfig {
            substeps,
            max_gs_colors: 32,
            body_cap: n.max(100_000),
        },
        device,
    );
    tier.set_mode(&world, RequestedMode::Gpu)
        .map_err(|e| e.to_string())?;

    let mut seed: u32 = 0x9e37_79b9;
    let mut next_f = || -> f32 {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        ((seed >> 8) as f32) / 16_777_216.0
    };
    let sphere = ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5));
    for _ in 0..n {
        let mut def = BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(
                (next_f() - 0.5) * 200.0,
                next_f() * 100.0 + 1.0,
                (next_f() - 0.5) * 200.0,
            ),
            sphere.clone(),
        );
        def.linear_velocity = Vec3::new(
            (next_f() - 0.5) * 4.0,
            (next_f() - 0.5) * 4.0,
            (next_f() - 0.5) * 4.0,
        );
        def.angular_velocity = Vec3::new(0.2, -0.3, 0.1);
        let id = world.create_body(&def).map_err(|e| format!("{e:?}"))?;
        let generation = world.body_generation(id).unwrap_or(0);
        tier.tag_body(&world, id, generation).map_err(|e| e.to_string())?;
    }
    tier.sync_from_world(&world).map_err(|e| e.to_string())?;

    // 1 warmup frame (excluded from median).
    let warmup = tier
        .step_integrate_and_sleep(&mut world, dt, substeps)
        .map_err(|e| e.to_string())?;
    println!(
        "n={n} substeps={substeps} warmup source={} integrate={:.4} sleep={:.4} total={:.4}",
        timing_name(warmup.source),
        warmup.integrate_ms,
        warmup.sleep_ms,
        warmup.integrate_ms + warmup.sleep_ms,
    );

    let mut samples = [[0.0_f32; 3]; 3];
    let mut source = warmup.source;
    for (frame, sample) in samples.iter_mut().enumerate() {
        let t = tier
            .step_integrate_and_sleep(&mut world, dt, substeps)
            .map_err(|e| e.to_string())?;
        source = t.source;
        let total = t.integrate_ms + t.sleep_ms;
        *sample = [t.integrate_ms, t.sleep_ms, total];
        println!(
            "n={n} substeps={substeps} frame={frame} source={} integrate={:.4} sleep={:.4} total={:.4}",
            timing_name(source),
            t.integrate_ms,
            t.sleep_ms,
            total,
        );
    }

    let mut median = [0.0_f32; 3];
    for (col, out) in median.iter_mut().enumerate() {
        let mut vals = [samples[0][col], samples[1][col], samples[2][col]];
        vals.sort_by(f32::total_cmp);
        *out = vals[1];
    }
    println!(
        "n={n} substeps={substeps} median source={} integrate={:.4} sleep={:.4} total={:.4}",
        timing_name(source),
        median[0],
        median[1],
        median[2],
    );

    // Post-timing verification (excluded from GPU timestamps): confirm every body integrated.
    let rb = tier.readback_soa(&world).map_err(|e| e.to_string())?;
    let expected_moves = 4 * substeps;
    let moved_all = rb.move_counts.len() == n as usize && rb.move_counts.iter().all(|&c| c == expected_moves);
    let all_finite = rb
        .position
        .iter()
        .all(|p| p.data[0].is_finite() && p.data[1].is_finite() && p.data[2].is_finite());
    println!(
        "n={n} substeps={substeps} verify moved_all={moved_all} expected_moves={expected_moves} all_finite={all_finite}"
    );
    if !moved_all || !all_finite {
        return Err(format!(
            "post-timing verification failed: moved_all={moved_all} all_finite={all_finite}"
        ));
    }
    Ok(())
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
