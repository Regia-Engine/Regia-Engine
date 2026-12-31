// SPDX-License-Identifier: MPL-2.0
//! Tier-1 GPU physics coupling and batched query speed-bar benchmark
//! (`docs/specs/146-gpu-physics.md` §§ 5, 6, 9; ADR-15690, ADR-16922).
//!
//! Measures the two RTX 5080 acceptance bars (median of 3 runs, GPU compute-pass timestamps):
//! 1. Upload of 1,000 kinematic CPU obstacles plus readback of the impulse ring (`<= 1.0 ms`).
//! 2. 1,000 rays against GPU bodies (`<= 1.0 ms` GPU time, readback excluded from GPU timestamp
//!    and reported on its own line).

use regia_phys_core::linalg::Vec3;
use regia_phys_core::{BodyDef, BodyType, Mode, Shape, ShapeDef, World, WorldDef};
use regia_phys_gpu::gpu::GpuPhysicsDevice;
use regia_phys_gpu::{
    BroadphaseConfig, GpuPhysicsTier, PickerConfig, RayQuery, RequestedMode, SolverConfig, WorldAuthority,
};

fn median3(mut values: [f32; 3]) -> f32 {
    values.sort_by(f32::total_cmp);
    values[1]
}

fn bench_obstacles(obstacle_count: u32, dynamic_count: u32) -> Result<(f32, f32, f32, u32, String), String> {
    let mut world = World::new(WorldDef {
        mode: Mode::Fast,
        gravity: Vec3::ZERO,
        ..WorldDef::default()
    });
    let dev = GpuPhysicsDevice::open().map_err(|e| format!("open device: {e}"))?;
    let adapter = dev.adapter_line();
    let mut tier = GpuPhysicsTier::with_gpu_device(
        WorldAuthority::for_core_world(&world),
        PickerConfig::discrete_default(),
        dev,
    );
    tier.set_mode(&world, RequestedMode::Gpu)
        .map_err(|e| format!("set_mode: {e}"))?;

    let mut obs_keys = Vec::with_capacity(obstacle_count as usize);
    for i in 0..obstacle_count {
        let gx = (i % 32) as f32 * 2.5;
        let gz = (i / 32) as f32 * 2.5;
        let mut def = BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(gx, 0.0, gz),
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
        );
        def.linear_velocity = Vec3::new(1.0, 0.0, 0.0);
        let id = world
            .create_body(&def)
            .map_err(|e| format!("create obstacle: {e:?}"))?;
        let generation = world.body_generation(id).unwrap_or(0);
        obs_keys.push((id, generation));
    }

    for i in 0..dynamic_count {
        let gx = (i % 32) as f32 * 2.5;
        let gz = (i / 32) as f32 * 2.5;
        let mut def = BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(gx, 0.75, gz),
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
        );
        def.linear_velocity = Vec3::new(0.0, -2.0, 0.0);
        let id = world
            .create_body(&def)
            .map_err(|e| format!("create dyn: {e:?}"))?;
        let generation = world.body_generation(id).unwrap_or(0);
        tier.tag_body(&world, id, generation)
            .map_err(|e| format!("tag dyn: {e}"))?;
    }

    tier.sync_cpu_obstacles(&world, &obs_keys)
        .map_err(|e| format!("sync obstacles: {e}"))?;

    // Run one contact step so the impulse ring contains live records.
    tier.step_gpu_frame(
        &world,
        1.0 / 60.0,
        1,
        BroadphaseConfig::default(),
        SolverConfig::default(),
    )
    .map_err(|e| format!("step_gpu_frame: {e}"))?;

    // Warm up once before taking 3 timed samples.
    let _ = tier
        .bench_upload_obstacles_and_readback_impulses(&world)
        .map_err(|e| format!("warmup coupling bench: {e}"))?;

    let mut upload_ms = [0.0_f32; 3];
    let mut rb_ms = [0.0_f32; 3];
    let mut total_ms = [0.0_f32; 3];
    let mut impulse_count = 0u32;
    for k in 0..3 {
        let rep = tier
            .bench_upload_obstacles_and_readback_impulses(&world)
            .map_err(|e| format!("coupling bench rep {k}: {e}"))?;
        upload_ms[k] = rep.upload_gpu_ms;
        rb_ms[k] = rep.readback_ms;
        total_ms[k] = rep.total_ms;
        impulse_count = rep.impulse_count;
    }
    Ok((
        median3(upload_ms),
        median3(rb_ms),
        median3(total_ms),
        impulse_count,
        adapter,
    ))
}

fn bench_rays(body_count: u32, ray_count: u32) -> Result<(f32, f32, usize, String), String> {
    let mut world = World::new(WorldDef {
        mode: Mode::Fast,
        gravity: Vec3::ZERO,
        ..WorldDef::default()
    });
    let dev = GpuPhysicsDevice::open().map_err(|e| format!("open device: {e}"))?;
    let adapter = dev.adapter_line();
    let mut tier = GpuPhysicsTier::with_gpu_device(
        WorldAuthority::for_core_world(&world),
        PickerConfig::discrete_default(),
        dev,
    );
    tier.set_mode(&world, RequestedMode::Gpu)
        .map_err(|e| format!("set_mode: {e}"))?;

    let side = (body_count as f32).cbrt().ceil().max(1.0) as u32;
    for i in 0..body_count {
        let x = (i % side) as f32 * 2.5;
        let y = ((i / side) % side) as f32 * 2.5;
        let z = (i / (side * side)) as f32 * 2.5;
        let id = world
            .create_body(&BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(x, y, z),
                ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
            ))
            .map_err(|e| format!("create body: {e:?}"))?;
        let generation = world.body_generation(id).unwrap_or(0);
        tier.tag_body(&world, id, generation)
            .map_err(|e| format!("tag body: {e}"))?;
    }

    tier.step_gpu_frame(
        &world,
        1.0 / 60.0,
        1,
        BroadphaseConfig::default(),
        SolverConfig::default(),
    )
    .map_err(|e| format!("step_gpu_frame: {e}"))?;

    let rays: Vec<RayQuery> = (0..ray_count)
        .map(|i| {
            let b = i % body_count.max(1);
            let x = (b % side) as f32 * 2.5;
            let y = ((b / side) % side) as f32 * 2.5;
            RayQuery::new([x, y, -5.0], [0.0, 0.0, 1.0], (side as f32) * 3.0 + 10.0)
        })
        .collect();

    // Warm up query body packing + pipeline once.
    let _ = tier
        .bench_ray_batch(&world, &rays)
        .map_err(|e| format!("warmup ray bench: {e}"))?;

    let mut gpu_ms = [0.0_f32; 3];
    let mut rb_ms = [0.0_f32; 3];
    let mut hit_count = 0usize;
    for k in 0..3 {
        let (rep, hits) = tier
            .bench_ray_batch(&world, &rays)
            .map_err(|e| format!("ray bench rep {k}: {e}"))?;
        gpu_ms[k] = rep.gpu_ms;
        rb_ms[k] = rep.readback_ms;
        hit_count = hits.iter().filter(|h| h.is_some()).count();
    }
    Ok((median3(gpu_ms), median3(rb_ms), hit_count, adapter))
}

fn main() {
    match bench_obstacles(1_000, 1_000) {
        Ok((upload_gpu_ms, rb_ms, total_ms, impulses, adapter)) => {
            println!("ADAPTER: {adapter}");
            println!(
                "COUPLING_1000_OBSTACLES: upload_gpu_ms={upload_gpu_ms:.4} readback_ms={rb_ms:.4} total_ms={total_ms:.4} impulses={impulses} bar_ms=1.0000 pass={}",
                total_ms <= 1.0
            );
            if total_ms > 1.0 {
                for probe_n in [750, 500, 250, 128, 64] {
                    if let Ok((u, r, t, imp, _)) = bench_obstacles(probe_n, probe_n) {
                        println!(
                            "COUPLING_PROBE_{probe_n}: upload_gpu_ms={u:.4} readback_ms={r:.4} total_ms={t:.4} impulses={imp}"
                        );
                        if t <= 1.0 {
                            println!("COUPLING_MAX_BATCH_UNDER_1MS: {probe_n}");
                            break;
                        }
                    }
                }
            }
        }
        Err(err) => {
            eprintln!("COUPLING_BENCH_ERROR: {err}");
            std::process::exit(1);
        }
    }

    match bench_rays(10_000, 1_000) {
        Ok((gpu_ms, rb_ms, hits, _adapter)) => {
            println!(
                "RAYS_1000_ON_10K_BODIES: gpu_ms={gpu_ms:.4} hits={hits}/1000 bar_ms=1.0000 pass={}",
                gpu_ms <= 1.0
            );
            println!("RAYS_1000_READBACK_SEPARATE: readback_ms={rb_ms:.4}");
            if gpu_ms > 1.0 {
                for probe_n in [750, 500, 250, 128, 64] {
                    if let Ok((g, r, h, _)) = bench_rays(10_000, probe_n) {
                        println!("RAYS_PROBE_{probe_n}: gpu_ms={g:.4} readback_ms={r:.4} hits={h}/{probe_n}");
                        if g <= 1.0 {
                            println!("RAYS_MAX_BATCH_UNDER_1MS: {probe_n}");
                            break;
                        }
                    }
                }
            }
        }
        Err(err) => {
            eprintln!("RAYS_BENCH_ERROR: {err}");
            std::process::exit(1);
        }
    }
}
