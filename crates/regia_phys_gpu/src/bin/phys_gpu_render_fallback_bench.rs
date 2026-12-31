// SPDX-License-Identifier: MPL-2.0
//! Instanced GPU-pose draw and CPU fallback benchmark binary for tier-1 GPU physics
//! (`docs/specs/146-gpu-physics.md` § 7, § 9; ADR-15690, ADR-15780).
//!
//! Arguments: `[N]` (default: `100000`). Set `--draw-only` or `--cpu-only` to run one half.
//! - Draw slice: times `PoseDrawRenderer::record_into_encoder` on `N` GPU-resident debris bodies
//!   with GPU render-pass timestamps around the draw pass only (median of 3 frames after 1 warmup,
//!   zero GPU->CPU pose readback). Bar on RTX 5080: `<= 1.0 ms` at `N = 100_000`.
//! - CPU fallback slice: times one `regia_phys_core::World::step` (`Mode::Fast`) on `N` spheres
//!   with no GPU, reporting milliseconds (informational, no 60 Hz claim).

use std::time::Instant;

use regia_phys_core::linalg::Vec3;
use regia_phys_core::{BodyDef, BodyType, ExecConfig, Mode, Shape, ShapeDef, World, WorldDef};
use regia_phys_gpu::gpu::{GpuPhysicsDevice, TimingSource};
use regia_phys_gpu::{GpuPhysicsTier, PickerConfig, RequestedMode, WorldAuthority};
use regia_render::{PoseDrawConfig, PoseDrawRenderer, PoseDrawTarget, PoseMeshVertex};
use regia_vfx::GpuTimer;

fn main() {
    if let Err(err) = run() {
        eprintln!("phys_gpu_render_fallback_bench: {err}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("phys_gpu_render_fallback_bench [N] [--draw-only | --cpu-only]");
        println!("default: N=100000, runs both GPU instanced draw and CPU fallback benchmarks");
        return Ok(());
    }
    let draw_only = args.iter().any(|a| a == "--draw-only");
    let cpu_only = args.iter().any(|a| a == "--cpu-only");
    let count = args
        .iter()
        .find(|a| !a.starts_with("--"))
        .map(|a| a.parse::<u32>().map_err(|e| format!("bad count {a}: {e}")))
        .transpose()?
        .unwrap_or(100_000);

    println!("host: {}", hostname());
    println!(
        "vk_icd: {}",
        std::env::var("VK_ICD_FILENAMES").unwrap_or_default()
    );
    println!(
        "REGIA_GPU_INDEX: {}",
        std::env::var("REGIA_GPU_INDEX").unwrap_or_default()
    );

    if !cpu_only {
        bench_gpu_instanced_draw(count)?;
    }
    if !draw_only {
        bench_cpu_fallback(count)?;
    }
    Ok(())
}

fn populate_scattered_spheres(
    world: &mut World,
    n: u32,
) -> Result<Vec<(regia_phys_core::BodyId, u32)>, String> {
    let mut seed: u32 = 0x9e37_79b9;
    let mut next_f = || -> f32 {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        ((seed >> 8) as f32) / 16_777_216.0
    };
    let sphere = ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5));
    let mut out = Vec::with_capacity(n as usize);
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
        let id = world.create_body(&def).map_err(|e| format!("{e:?}"))?;
        let generation = world.body_generation(id).unwrap_or(0);
        out.push((id, generation));
    }
    Ok(out)
}

fn bench_gpu_instanced_draw(n: u32) -> Result<(), String> {
    let dt = 1.0_f32 / 60.0_f32;
    let mut world = World::new(WorldDef {
        mode: Mode::Fast,
        gravity: Vec3::new(0.0, -10.0, 0.0),
        substeps: 1,
        ..WorldDef::default()
    });
    let bodies = populate_scattered_spheres(&mut world, n)?;

    let device = GpuPhysicsDevice::open().map_err(|e| e.to_string())?;
    println!("selection: {}", device.selection_line());
    println!("device: {}", device.adapter_line());
    println!("timing: {}", timing_name(device.timing_source()));
    let render_dev = device.render_device().clone();

    let mut tier = GpuPhysicsTier::with_gpu_device(
        WorldAuthority::for_core_world(&world),
        PickerConfig {
            substeps: 1,
            max_gs_colors: 32,
            body_cap: n.max(100_000),
        },
        device,
    );
    tier.set_mode(&world, RequestedMode::Gpu)
        .map_err(|e| e.to_string())?;
    for &(id, generation) in &bodies {
        tier.tag_body(&world, id, generation).map_err(|e| e.to_string())?;
    }
    tier.step_frame(&mut world, dt).map_err(|e| e.to_string())?;

    let source = tier
        .pose_instanced_source(
            &world,
            PoseDrawConfig {
                scale: [0.5, 0.5, 0.5],
                ..PoseDrawConfig::default()
            },
        )
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "no pose source for instanced draw bench".to_string())?;

    let color_tex = render_dev.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("phys_gpu draw bench color"),
        size: wgpu::Extent3d {
            width: 1280,
            height: 720,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba16Float,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    });
    let depth_tex = render_dev.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("phys_gpu draw bench depth"),
        size: wgpu::Extent3d {
            width: 1280,
            height: 720,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Depth32Float,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    });
    let color_view = color_tex.create_view(&wgpu::TextureViewDescriptor::default());
    let depth_view = depth_tex.create_view(&wgpu::TextureViewDescriptor::default());

    let (verts, indices) = PoseMeshVertex::unit_box();
    let mut renderer = PoseDrawRenderer::new(
        &render_dev.device,
        wgpu::TextureFormat::Rgba16Float,
        Some(wgpu::TextureFormat::Depth32Float),
        &verts,
        &indices,
    )
    .map_err(|e| e.to_string())?;

    let view_proj = (regia_core::glam::camera::rh::proj::directx::perspective(
        60.0_f32.to_radians(),
        16.0 / 9.0,
        0.1,
        500.0,
    ) * regia_core::glam::camera::rh::view::look_at_mat4(
        regia_core::glam::Vec3::new(0.0, 60.0, 180.0),
        regia_core::glam::Vec3::new(0.0, 40.0, 0.0),
        regia_core::glam::Vec3::Y,
    ))
    .to_cols_array_2d();

    let timer = if render_dev
        .device
        .features()
        .contains(wgpu::Features::TIMESTAMP_QUERY)
    {
        GpuTimer::new(&render_dev.device, 2)
    } else {
        None
    };

    let mut measure_one = |label: &str| -> Result<(f32, &'static str), String> {
        if let Some(t) = timer.as_ref() {
            let mut encoder = render_dev
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("phys_gpu draw bench encoder"),
                });
            renderer.record_into_encoder(
                &render_dev.device,
                &render_dev.queue,
                &mut encoder,
                PoseDrawTarget {
                    color_view: &color_view,
                    depth_view: Some(&depth_view),
                    view_proj,
                    pre_exposure: 1.0,
                    timestamp_writes: Some(wgpu::RenderPassTimestampWrites {
                        query_set: t.query_set(),
                        beginning_of_pass_write_index: Some(0),
                        end_of_pass_write_index: Some(1),
                    }),
                },
                &source,
            );
            t.resolve(&mut encoder, 2);
            render_dev.queue.submit([encoder.finish()]);
            let _ = render_dev.device.poll(wgpu::PollType::wait_indefinitely());
            let ms = t
                .read_ms(&render_dev.device, &render_dev.queue)
                .ok_or_else(|| format!("timestamp readback failed for {label}"))?;
            let draw_ms = *ms.first().ok_or_else(|| "missing draw timestamp".to_string())?;
            Ok((draw_ms, "gpu_timestamp"))
        } else {
            let t0 = Instant::now();
            renderer
                .draw_offscreen(
                    &render_dev.device,
                    &render_dev.queue,
                    PoseDrawTarget {
                        color_view: &color_view,
                        depth_view: Some(&depth_view),
                        view_proj,
                        pre_exposure: 1.0,
                        timestamp_writes: None,
                    },
                    &source,
                )
                .map_err(|e| e.to_string())?;
            Ok((t0.elapsed().as_secs_f32() * 1_000.0, "cpu_elapsed"))
        }
    };

    let (warmup_ms, src_name) = measure_one("warmup")?;
    println!("draw n={n} warmup source={src_name} draw_ms={warmup_ms:.4}");

    let mut samples = [0.0_f32; 3];
    for (frame, sample) in samples.iter_mut().enumerate() {
        let (ms, src) = measure_one("frame")?;
        *sample = ms;
        println!("draw n={n} frame={frame} source={src} draw_ms={ms:.4}");
    }
    samples.sort_by(f32::total_cmp);
    let median_ms = samples[1];
    let draw_stats = renderer.stats();
    let pose_copies = tier.frame_stats().pose_readback_copies;
    println!(
        "draw n={n} median source={src_name} draw_ms={median_ms:.4} instances={} staging_copies={} pose_readback_copies={pose_copies}",
        draw_stats.last_instance_count, draw_stats.staging_copies
    );
    if draw_stats.staging_copies != 0 || pose_copies != 0 {
        return Err(format!(
            "unexpected pose readback copies: draw={} device={pose_copies}",
            draw_stats.staging_copies
        ));
    }
    Ok(())
}

fn bench_cpu_fallback(n: u32) -> Result<(), String> {
    let dt = 1.0_f32 / 60.0_f32;
    let mut world = World::new(WorldDef {
        mode: Mode::Fast,
        gravity: Vec3::new(0.0, -10.0, 0.0),
        substeps: 1,
        ..WorldDef::default()
    });
    let workers = std::env::var("PHYS_CPU_WORKERS")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(1)
        .max(1);
    world.set_exec_config(ExecConfig {
        worker_count: workers,
        ..ExecConfig::default()
    });
    let _bodies = populate_scattered_spheres(&mut world, n)?;

    // One warmup step, then measure 3 steps and report median.
    let t_warm = Instant::now();
    world.step(dt);
    let warm_ms = t_warm.elapsed().as_secs_f32() * 1_000.0;
    println!("cpu_fallback n={n} workers={workers} substeps=1 warmup step_ms={warm_ms:.4}");

    let mut samples = [0.0_f32; 3];
    for (frame, sample) in samples.iter_mut().enumerate() {
        let t0 = Instant::now();
        world.step(dt);
        let ms = t0.elapsed().as_secs_f32() * 1_000.0;
        *sample = ms;
        println!("cpu_fallback n={n} workers={workers} substeps=1 frame={frame} step_ms={ms:.4}");
    }
    samples.sort_by(f32::total_cmp);
    println!(
        "cpu_fallback n={n} workers={workers} substeps=1 median step_ms={:.4}",
        samples[1]
    );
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
