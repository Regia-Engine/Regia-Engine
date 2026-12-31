// SPDX-License-Identifier: MPL-2.0
//! Cost of a 2 m flat dig that slumps to the angle of repose (ADR-16530).
//!
//! The tile is 513 × 513 samples over 512 m (CDLOD grid 16, root level 5). Each measured
//! iteration commits the dig with automatic slump enabled, flushes the chunked collider, steps
//! physics, and renders one offscreen frame. Timings are printed. There is no wall-clock assertion.
//! Record the RTX 5080 link (Gen5 x8) beside the printed numbers.

#![cfg(feature = "client")]

use std::time::{Duration, Instant};

use regia_app::{App, FixedTime, TimeUpdateStrategy};
use regia_core::math::Vec3;
use regia_framework::terrain_collider::{
    RuntimeTerrainCollider, RuntimeTerrainColliderPlugin, TerrainColliderConfig, flush_terrain_collider_rect,
};
use regia_physics::{PhysicsPlugin, PhysicsWorld, QueryFilter, WorldQueries};
use regia_render::{
    AtmosphereParameters, AtmospherePreset, DirectionalLightUniform, FrameQuality, FrameRenderer, LabScene,
    OutdoorParams, PostSettings, RenderDevice, RenderProfile, RenderProfilePreset, SharedPassDraw,
};
use regia_terrain::{
    CdlodConfig, DeformOp, DeformRegion, FalloffProfile, GpuSandSlump, GpuSandSlumpHandle, LayerDesc,
    LayerTextures, MaterialParams, MinMaxPyramid, Rgba8Image, SandSlumpRuntime, SandSlumpSettings,
    SandSlumpSolverKind, Terrain, TerrainDeformation, TerrainLayers, TerrainMap, TerrainMaterial,
    TerrainPlugin, TerrainSharedDraw, commit_terrain_deformation, linear_to_srgb8,
    restore_terrain_deformation, sand_wet::write_png,
};

/// 512 cells at CDLOD grid 16 and root level 5, plus the edge sample.
const SIDE: u32 = 513;
const WORLD_M: f32 = 512.0;
const ROOT_LEVEL: u32 = 5;
const CHUNK_CELLS: usize = 64;
const WARMUP_ITERS: usize = 2;
const MEASURED_ITERS: usize = 8;

fn percentile_ms(samples: &mut [f64], p: f64) -> f64 {
    samples.sort_by(|a, b| a.total_cmp(b));
    let idx = ((samples.len() as f64 - 1.0) * p).round() as usize;
    samples[idx.min(samples.len() - 1)]
}

fn solid_layer(rgb: [f32; 3]) -> LayerTextures {
    let r = linear_to_srgb8(rgb[0]);
    let g = linear_to_srgb8(rgb[1]);
    let b = linear_to_srgb8(rgb[2]);
    LayerTextures {
        albedo: Rgba8Image::solid(32, 32, [r, g, b, 255]),
        normal: Rgba8Image::neutral_normal(32),
        height: Rgba8Image::neutral_height(32),
        orm: Rgba8Image::solid(32, 32, [255, 230, 0, 255]),
        use_orm: false,
    }
}

#[test]
#[ignore = "2 m dig plus sand slump on a GPU; run on the RTX 5080 with --ignored --nocapture"]
fn bench_2m_dig_slumps_and_keeps_mass() {
    let dev = RenderDevice::headless().expect("headless GPU device");
    let map = TerrainMap::from_heights(
        SIDE,
        SIDE,
        vec![0.0; (SIDE * SIDE) as usize],
        WORLD_M,
        100.0,
        -50.0,
    )
    .expect("513 map");
    let layers = TerrainLayers {
        layers: vec![LayerDesc::ground()],
        ..Default::default()
    };
    let mut draw =
        TerrainSharedDraw::new(&dev, map.clone(), &layers, CdlodConfig::default(), ROOT_LEVEL).expect("draw");
    draw.set_material(
        &TerrainMaterial {
            layers: vec![Some(solid_layer([0.76, 0.68, 0.48]))],
            macro_set: None,
            params: MaterialParams::default(),
        },
        &[],
    )
    .expect("material");
    let patches_handle = draw.height_patches_handle();

    let mut renderer = FrameRenderer::new();
    renderer.set_outdoor(OutdoorParams {
        planet: AtmosphereParameters::from_preset(AtmospherePreset::Airless),
        ..OutdoorParams::default()
    });
    renderer.set_shared_draw(Some(Box::new(draw) as Box<dyn SharedPassDraw + Send + Sync>));

    let post = PostSettings {
        exposure_ev: 12.0,
        ..PostSettings::golden_deterministic()
    };
    let scene = LabScene {
        width: 320,
        height: 180,
        eye: [0.0, 24.0, -36.0],
        target: [0.0, 0.0, 0.0],
        fov_y: 0.9,
        near: 0.2,
        far: 800.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: true,
        exposure_ev: 12.0,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(post.clone()),
        directional: DirectionalLightUniform::new([-0.3, -0.7, 0.4], [1.0, 0.98, 0.92], 20_000.0),
        local_lights: Vec::new(),
        materials: Vec::new(),
        meshes: Vec::new(),
    };
    let mut quality =
        FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::DesktopHigh));
    quality.taau = false;
    quality.terrain_budget.anisotropy = 0;
    quality.gi_probes = false;
    quality.screen_space_gi = false;

    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    let fixed = FixedTime::default();
    app.insert_resource(fixed)
        .add_plugins((PhysicsPlugin, TerrainPlugin, RuntimeTerrainColliderPlugin));
    app.insert_resource(TerrainColliderConfig {
        chunk_cells: CHUNK_CELLS,
        max_chunks_per_frame: 64,
        enabled: true,
    });
    app.insert_resource(patches_handle);
    app.insert_resource(SandSlumpSettings {
        enabled: true,
        ..SandSlumpSettings::default()
    });

    let mut terrain = Terrain::new(
        &map.to_heightfield(),
        WORLD_M,
        100.0,
        -50.0,
        CdlodConfig::default(),
        ROOT_LEVEL,
        layers,
    )
    .expect("terrain");
    terrain.map = map;
    terrain.minmax = MinMaxPyramid::build(&terrain.map, ROOT_LEVEL).expect("minmax");
    app.world_mut().spawn(terrain);

    app.update();
    app.update();
    assert!(app.world().resource::<RuntimeTerrainCollider>().is_synced());
    {
        let mut frame = scene.as_frame_scene_with_quality(quality);
        frame.post = Some(&post);
        let _ = renderer.render_offscreen(&dev, &frame).expect("warm frame");
    }

    let mut total_ms = Vec::with_capacity(MEASURED_ITERS);
    let mut commit_ms = Vec::with_capacity(MEASURED_ITERS);
    let mut collider_ms = Vec::with_capacity(MEASURED_ITERS);
    let mut gpu_ms = Vec::with_capacity(MEASURED_ITERS);
    let mut chunks_rebuilt_last = 0u32;
    let mut hit_y = 0.0f32;

    for iter in 0..(WARMUP_ITERS + MEASURED_ITERS) {
        let offset = (iter as f32 - 4.0) * 20.0;
        let center = [offset, offset * 0.4];
        let t0 = Instant::now();
        let tx = app
            .world_mut()
            .resource_mut::<TerrainDeformation>()
            .begin(DeformRegion::Full)
            .expect("begin");
        app.world_mut()
            .resource_mut::<TerrainDeformation>()
            .submit(
                tx,
                DeformOp::Dig {
                    center,
                    radius_m: 2.0,
                    depth_m: 2.0,
                    falloff: FalloffProfile::Flat,
                },
            )
            .expect("submit");
        let commit = commit_terrain_deformation(app.world_mut(), tx).expect("commit");
        let t_commit = Instant::now();
        assert!(commit.samples_changed > 0, "dig wrote no samples");
        let slump = app
            .world()
            .resource::<TerrainDeformation>()
            .last_slump()
            .expect("automatic slump");
        assert_eq!(slump.mass_error_mm, 0, "slump changed the sample-height sum");
        assert!(slump.samples_moved > 0, "slump moved no samples");

        chunks_rebuilt_last = flush_terrain_collider_rect(app.world_mut(), &commit.dirty_rect);
        app.update();
        let t_collider = Instant::now();

        {
            let mut frame = scene.as_frame_scene_with_quality(quality);
            frame.post = Some(&post);
            let _ = renderer.render_offscreen(&dev, &frame).expect("frame");
        }
        let t_gpu = Instant::now();

        if iter >= WARMUP_ITERS {
            commit_ms.push((t_commit - t0).as_secs_f64() * 1000.0);
            collider_ms.push((t_collider - t_commit).as_secs_f64() * 1000.0);
            gpu_ms.push((t_gpu - t_collider).as_secs_f64() * 1000.0);
            total_ms.push((t_gpu - t0).as_secs_f64() * 1000.0);
        }

        if iter + 1 == WARMUP_ITERS + MEASURED_ITERS {
            let queries = WorldQueries {
                world: app.world().resource::<PhysicsWorld>(),
                layers: None,
            };
            let hit = queries
                .raycast(
                    Vec3::new(center[0], 40.0, center[1]),
                    Vec3::NEG_Y,
                    80.0,
                    QueryFilter::new(),
                )
                .expect("raycast hit the slumped tile");
            hit_y = hit.point.y;
        }

        let rest = restore_terrain_deformation(app.world_mut(), 0).expect("restore");
        flush_terrain_collider_rect(app.world_mut(), &rest.dirty_rect);
        app.update();
    }

    let tot_p50 = percentile_ms(&mut total_ms, 0.50);
    let tot_p95 = percentile_ms(&mut total_ms, 0.95);
    let c_p50 = percentile_ms(&mut commit_ms, 0.50);
    let c_p95 = percentile_ms(&mut commit_ms, 0.95);
    let col_p50 = percentile_ms(&mut collider_ms, 0.50);
    let col_p95 = percentile_ms(&mut collider_ms, 0.95);
    let g_p50 = percentile_ms(&mut gpu_ms, 0.50);
    let g_p95 = percentile_ms(&mut gpu_ms, 0.95);
    println!(
        "SANDSLUMP_BENCH [2m_dig] tile={SIDE}x{SIDE} world_m={WORLD_M} chunk={CHUNK_CELLS} \
         pcie=Gen5x8 chunks_rebuilt={chunks_rebuilt_last} raycast_y={hit_y:.3} \
         total_p50_ms={tot_p50:.3} total_p95_ms={tot_p95:.3} \
         cpu_commit_p50_ms={c_p50:.3} cpu_commit_p95_ms={c_p95:.3} \
         collider_p50_ms={col_p50:.3} collider_p95_ms={col_p95:.3} \
         gpu_frame_p50_ms={g_p50:.3} gpu_frame_p95_ms={g_p95:.3}"
    );
}

#[test]
#[ignore = "2 m dig with GPU sand slump timestamps and dug vertical wall before/after shots; run on RTX 5080 with --ignored --nocapture"]
fn bench_2m_dig_gpu_slump_and_wall_shots() {
    let dev = RenderDevice::headless().expect("headless GPU device");
    let gpu_runner = GpuSandSlump::from_render_device(&dev);
    let adapter_name = gpu_runner.adapter_name().to_owned();
    let ts_supported = gpu_runner.timestamps_supported();
    let gpu_handle = GpuSandSlumpHandle::new(gpu_runner);

    // Part 1: Before/after headless renders of a dug vertical wall (written if SAND_SLUMP_SHOTS_DIR is set).
    let wall_side = 65u32;
    let wall_world_m = 64.0f32;
    let wall_map = TerrainMap::from_heights(
        wall_side,
        wall_side,
        vec![0.0; (wall_side * wall_side) as usize],
        wall_world_m,
        100.0,
        -50.0,
    )
    .expect("wall map");
    let wall_layers = TerrainLayers {
        layers: vec![LayerDesc::ground()],
        ..Default::default()
    };
    let mut wall_draw =
        TerrainSharedDraw::new(&dev, wall_map.clone(), &wall_layers, CdlodConfig::default(), 3)
            .expect("wall draw");
    wall_draw
        .set_material(
            &TerrainMaterial {
                layers: vec![Some(solid_layer([0.78, 0.70, 0.50]))],
                macro_set: None,
                params: MaterialParams::default(),
            },
            &[],
        )
        .expect("wall material");
    let wall_patches = wall_draw.height_patches_handle();

    let mut wall_renderer = FrameRenderer::new();
    wall_renderer.set_outdoor(OutdoorParams {
        planet: AtmosphereParameters::from_preset(AtmospherePreset::Airless),
        ..OutdoorParams::default()
    });
    wall_renderer.set_shared_draw(Some(Box::new(wall_draw) as Box<dyn SharedPassDraw + Send + Sync>));

    let post = PostSettings {
        exposure_ev: 12.0,
        ..PostSettings::golden_deterministic()
    };
    let wall_scene = LabScene {
        width: 640,
        height: 360,
        eye: [0.0, 14.0, -22.0],
        target: [0.0, -1.5, 0.0],
        fov_y: 0.85,
        near: 0.2,
        far: 400.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: true,
        exposure_ev: 12.0,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(post.clone()),
        directional: DirectionalLightUniform::new([-0.55, -0.65, 0.52], [1.0, 0.97, 0.90], 20_000.0),
        local_lights: Vec::new(),
        materials: Vec::new(),
        meshes: Vec::new(),
    };
    let mut quality =
        FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::DesktopHigh));
    quality.taau = false;
    quality.terrain_budget.anisotropy = 0;
    quality.gi_probes = false;
    quality.screen_space_gi = false;

    let mut wall_app = App::new();
    wall_app.add_plugins(TerrainPlugin);
    wall_app.insert_resource(wall_patches);
    wall_app.insert_resource(gpu_handle.clone());
    let mut wall_terrain = Terrain::new(
        &wall_map.to_heightfield(),
        wall_world_m,
        100.0,
        -50.0,
        CdlodConfig::default(),
        3,
        wall_layers,
    )
    .expect("wall terrain");
    wall_terrain.map = wall_map;
    wall_terrain.minmax = MinMaxPyramid::build(&wall_terrain.map, 3).expect("wall minmax");
    wall_app.world_mut().spawn(wall_terrain);
    wall_app.update();

    // Carve a sharp 4 m vertical wall dig without slumping yet -> capture "before" image.
    let tx_wall = wall_app
        .world_mut()
        .resource_mut::<TerrainDeformation>()
        .begin(DeformRegion::Full)
        .expect("begin wall dig");
    wall_app
        .world_mut()
        .resource_mut::<TerrainDeformation>()
        .submit(
            tx_wall,
            DeformOp::Dig {
                center: [0.0, 0.0],
                radius_m: 6.0,
                depth_m: 4.0,
                falloff: FalloffProfile::Flat,
            },
        )
        .expect("submit wall dig");
    let _ = commit_terrain_deformation(wall_app.world_mut(), tx_wall).expect("commit wall dig");
    wall_app.update();

    let before_pixels = {
        let mut frame = wall_scene.as_frame_scene_with_quality(quality);
        frame.post = Some(&post);
        wall_renderer
            .render_offscreen(&dev, &frame)
            .expect("before wall frame")
            .pixels
    };

    // Now relax the vertical wall on the GPU -> capture "after" image.
    let tx_slump = wall_app
        .world_mut()
        .resource_mut::<TerrainDeformation>()
        .begin(DeformRegion::Full)
        .expect("begin wall slump");
    let defaults = SandSlumpSettings::default();
    wall_app
        .world_mut()
        .resource_mut::<TerrainDeformation>()
        .submit(
            tx_slump,
            DeformOp::SandSlump {
                center: [0.0, 0.0],
                radius_m: 20.0,
                dry_repose_tan: defaults.dry_repose_tan,
                wet_repose_tan: defaults.wet_repose_tan,
                soaked_repose_tan: defaults.soaked_repose_tan,
                moisture: 0.0,
                wet_at: defaults.wet_at,
                soaked_at: defaults.soaked_at,
                iterations: 64,
                rate: defaults.rate,
            },
        )
        .expect("submit wall slump");
    let _ = commit_terrain_deformation(wall_app.world_mut(), tx_slump).expect("commit wall slump");
    assert_eq!(
        wall_app.world().resource::<SandSlumpRuntime>().solver(),
        SandSlumpSolverKind::Gpu
    );
    let wall_stats = wall_app
        .world()
        .resource::<TerrainDeformation>()
        .last_slump()
        .expect("wall slump stats");
    assert_eq!(wall_stats.mass_error_mm, 0);
    assert!(wall_stats.samples_moved > 0);
    wall_app.update();

    let after_pixels = {
        let mut frame = wall_scene.as_frame_scene_with_quality(quality);
        frame.post = Some(&post);
        wall_renderer
            .render_offscreen(&dev, &frame)
            .expect("after wall frame")
            .pixels
    };
    assert_ne!(
        before_pixels, after_pixels,
        "dug vertical wall pixels must change after GPU slumping"
    );

    if let Ok(dir) = regia_core::brand::env_var("SAND_SLUMP_SHOTS_DIR") {
        let out_dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&out_dir).expect("create shots dir");
        write_png(&out_dir.join("wall-before.png"), 640, 360, &before_pixels).expect("write wall-before.png");
        write_png(&out_dir.join("wall-after.png"), 640, 360, &after_pixels).expect("write wall-after.png");
        println!(
            "SANDSLUMP_SHOTS dir={} moved={} mass_error_mm={} max_drop_mm={}",
            out_dir.display(),
            wall_stats.samples_moved,
            wall_stats.mass_error_mm,
            wall_stats.max_axis_drop_mm
        );
    }

    // Part 2: 2 m dig GPU slump timing on the same 513x513 / 512 m tile as the CPU bench.
    let map = TerrainMap::from_heights(
        SIDE,
        SIDE,
        vec![0.0; (SIDE * SIDE) as usize],
        WORLD_M,
        100.0,
        -50.0,
    )
    .expect("513 map");
    let layers = TerrainLayers {
        layers: vec![LayerDesc::ground()],
        ..Default::default()
    };
    let mut draw =
        TerrainSharedDraw::new(&dev, map.clone(), &layers, CdlodConfig::default(), ROOT_LEVEL).expect("draw");
    draw.set_material(
        &TerrainMaterial {
            layers: vec![Some(solid_layer([0.76, 0.68, 0.48]))],
            macro_set: None,
            params: MaterialParams::default(),
        },
        &[],
    )
    .expect("material");
    let patches_handle = draw.height_patches_handle();

    let mut renderer = FrameRenderer::new();
    renderer.set_outdoor(OutdoorParams {
        planet: AtmosphereParameters::from_preset(AtmospherePreset::Airless),
        ..OutdoorParams::default()
    });
    renderer.set_shared_draw(Some(Box::new(draw) as Box<dyn SharedPassDraw + Send + Sync>));

    let scene = LabScene {
        width: 320,
        height: 180,
        eye: [0.0, 24.0, -36.0],
        target: [0.0, 0.0, 0.0],
        fov_y: 0.9,
        near: 0.2,
        far: 800.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: true,
        exposure_ev: 12.0,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(post.clone()),
        directional: DirectionalLightUniform::new([-0.3, -0.7, 0.4], [1.0, 0.98, 0.92], 20_000.0),
        local_lights: Vec::new(),
        materials: Vec::new(),
        meshes: Vec::new(),
    };

    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    app.insert_resource(FixedTime::default()).add_plugins((
        PhysicsPlugin,
        TerrainPlugin,
        RuntimeTerrainColliderPlugin,
    ));
    app.insert_resource(TerrainColliderConfig {
        chunk_cells: CHUNK_CELLS,
        max_chunks_per_frame: 64,
        enabled: true,
    });
    app.insert_resource(patches_handle);
    app.insert_resource(gpu_handle);
    app.insert_resource(SandSlumpSettings {
        enabled: true,
        ..SandSlumpSettings::default()
    });

    let mut terrain = Terrain::new(
        &map.to_heightfield(),
        WORLD_M,
        100.0,
        -50.0,
        CdlodConfig::default(),
        ROOT_LEVEL,
        layers,
    )
    .expect("terrain");
    terrain.map = map;
    terrain.minmax = MinMaxPyramid::build(&terrain.map, ROOT_LEVEL).expect("minmax");
    app.world_mut().spawn(terrain);

    app.update();
    app.update();
    assert!(app.world().resource::<RuntimeTerrainCollider>().is_synced());
    {
        let mut frame = scene.as_frame_scene_with_quality(quality);
        frame.post = Some(&post);
        let _ = renderer.render_offscreen(&dev, &frame).expect("warm frame");
    }

    let mut total_ms = Vec::with_capacity(MEASURED_ITERS);
    let mut commit_ms = Vec::with_capacity(MEASURED_ITERS);
    let mut gpu_slump_ms = Vec::with_capacity(MEASURED_ITERS);
    let mut collider_ms = Vec::with_capacity(MEASURED_ITERS);
    let mut gpu_frame_ms = Vec::with_capacity(MEASURED_ITERS);
    let mut chunks_rebuilt_last = 0u32;
    let mut hit_y = 0.0f32;

    for iter in 0..(WARMUP_ITERS + MEASURED_ITERS) {
        let offset = (iter as f32 - 4.0) * 20.0;
        let center = [offset, offset * 0.4];
        let t0 = Instant::now();
        let tx = app
            .world_mut()
            .resource_mut::<TerrainDeformation>()
            .begin(DeformRegion::Full)
            .expect("begin");
        app.world_mut()
            .resource_mut::<TerrainDeformation>()
            .submit(
                tx,
                DeformOp::Dig {
                    center,
                    radius_m: 2.0,
                    depth_m: 2.0,
                    falloff: FalloffProfile::Flat,
                },
            )
            .expect("submit");
        let commit = commit_terrain_deformation(app.world_mut(), tx).expect("commit");
        let t_commit = Instant::now();
        assert!(commit.samples_changed > 0);
        let slump = app
            .world()
            .resource::<TerrainDeformation>()
            .last_slump()
            .expect("automatic gpu slump");
        assert_eq!(slump.mass_error_mm, 0);
        assert!(slump.samples_moved > 0);
        let pass_ms = app
            .world()
            .resource::<SandSlumpRuntime>()
            .last_gpu_time_ms()
            .expect("gpu slump timing");
        assert_eq!(
            app.world().resource::<SandSlumpRuntime>().solver(),
            SandSlumpSolverKind::Gpu
        );

        chunks_rebuilt_last = flush_terrain_collider_rect(app.world_mut(), &commit.dirty_rect);
        app.update();
        let t_collider = Instant::now();

        {
            let mut frame = scene.as_frame_scene_with_quality(quality);
            frame.post = Some(&post);
            let _ = renderer.render_offscreen(&dev, &frame).expect("frame");
        }
        let t_gpu = Instant::now();

        if iter >= WARMUP_ITERS {
            commit_ms.push((t_commit - t0).as_secs_f64() * 1000.0);
            gpu_slump_ms.push(pass_ms);
            collider_ms.push((t_collider - t_commit).as_secs_f64() * 1000.0);
            gpu_frame_ms.push((t_gpu - t_collider).as_secs_f64() * 1000.0);
            total_ms.push((t_gpu - t0).as_secs_f64() * 1000.0);
        }

        if iter + 1 == WARMUP_ITERS + MEASURED_ITERS {
            let queries = WorldQueries {
                world: app.world().resource::<PhysicsWorld>(),
                layers: None,
            };
            let hit = queries
                .raycast(
                    Vec3::new(center[0], 40.0, center[1]),
                    Vec3::NEG_Y,
                    80.0,
                    QueryFilter::new(),
                )
                .expect("raycast hit the gpu-slumped tile");
            hit_y = hit.point.y;
        }

        let rest = restore_terrain_deformation(app.world_mut(), 0).expect("restore");
        flush_terrain_collider_rect(app.world_mut(), &rest.dirty_rect);
        app.update();
    }

    let tot_p50 = percentile_ms(&mut total_ms, 0.50);
    let tot_p95 = percentile_ms(&mut total_ms, 0.95);
    let c_p50 = percentile_ms(&mut commit_ms, 0.50);
    let c_p95 = percentile_ms(&mut commit_ms, 0.95);
    let pass_p50 = percentile_ms(&mut gpu_slump_ms, 0.50);
    let pass_p95 = percentile_ms(&mut gpu_slump_ms, 0.95);
    let col_p50 = percentile_ms(&mut collider_ms, 0.50);
    let col_p95 = percentile_ms(&mut collider_ms, 0.95);
    let g_p50 = percentile_ms(&mut gpu_frame_ms, 0.50);
    let g_p95 = percentile_ms(&mut gpu_frame_ms, 0.95);
    println!(
        "SANDSLUMP_GPU_BENCH [2m_dig] adapter=\"{adapter_name}\" timestamps={ts_supported} \
         tile={SIDE}x{SIDE} world_m={WORLD_M} chunk={CHUNK_CELLS} \
         chunks_rebuilt={chunks_rebuilt_last} raycast_y={hit_y:.3} \
         gpu_slump_pass_p50_ms={pass_p50:.4} gpu_slump_pass_p95_ms={pass_p95:.4} \
         gpu_commit_p50_ms={c_p50:.3} gpu_commit_p95_ms={c_p95:.3} \
         collider_p50_ms={col_p50:.3} collider_p95_ms={col_p95:.3} \
         gpu_frame_p50_ms={g_p50:.3} gpu_frame_p95_ms={g_p95:.3} \
         total_p50_ms={tot_p50:.3} total_p95_ms={tot_p95:.3}"
    );
}
