// SPDX-License-Identifier: MPL-2.0
//! 4k terrain tile deformation cost measurement (ADR-16495):
//! measures p50 and p95 commit latency for a 1 m dig and a 10 m crater on a 4097 × 4097 (4k) tile,
//! including CPU deformation commit, `MinMaxPyramid` refresh, GPU height tile upload
//! (`TerrainSharedDraw` / `FrameRenderer`), and `phys_v2` chunked collider update
//! (`flush_terrain_collider_rect` + physics step).
//!
//! No wall-clock assertions are made (timings are printed to stdout for profiling).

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
    CdlodConfig, DeformOp, DeformRegion, FalloffProfile, LayerDesc, LayerTextures, MaterialParams,
    MinMaxPyramid, Rgba8Image, Terrain, TerrainDeformation, TerrainLayers, TerrainMap, TerrainMaterial,
    TerrainPlugin, TerrainSharedDraw, commit_terrain_deformation, linear_to_srgb8,
    restore_terrain_deformation,
};

const SIDE: u32 = 4097;
const WORLD_M: f32 = 4096.0;
const CHUNK_CELLS: usize = 64;
const WARMUP_ITERS: usize = 5;
const MEASURED_ITERS: usize = 40;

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
#[ignore = "4k tile GPU + phys_v2 benchmark; run explicitly on RTX 5080 with --ignored --nocapture"]
fn bench_4k_tile_1m_dig_and_10m_crater_with_collider_and_gpu() {
    let dev = RenderDevice::headless().expect("headless GPU device");
    let map = TerrainMap::from_heights(
        SIDE,
        SIDE,
        vec![0.0; (SIDE * SIDE) as usize],
        WORLD_M,
        100.0,
        -50.0,
    )
    .expect("4k map");
    let layers = TerrainLayers {
        layers: vec![LayerDesc::ground()],
        ..Default::default()
    };
    let mut draw =
        TerrainSharedDraw::new(&dev, map.clone(), &layers, CdlodConfig::default(), 5).expect("draw");
    draw.set_material(
        &TerrainMaterial {
            layers: vec![Some(solid_layer([0.82, 0.76, 0.62]))],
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
        eye: [0.0, 40.0, -60.0],
        target: [0.0, 0.0, 0.0],
        fov_y: 0.9,
        near: 0.2,
        far: 1200.0,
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
    let mut fixed = FixedTime::default();
    fixed.hz = 60.0;
    app.insert_resource(fixed)
        .add_plugins((PhysicsPlugin, TerrainPlugin, RuntimeTerrainColliderPlugin));
    app.insert_resource(TerrainColliderConfig {
        chunk_cells: CHUNK_CELLS,
        max_chunks_per_frame: 64,
        enabled: true,
    });
    app.insert_resource(patches_handle);

    let mut terrain = Terrain::new(
        &map.to_heightfield(),
        WORLD_M,
        100.0,
        -50.0,
        CdlodConfig::default(),
        5,
        layers,
    )
    .expect("terrain");
    terrain.map = map;
    terrain.minmax = MinMaxPyramid::build(&terrain.map, 5).expect("minmax");
    app.world_mut().spawn(terrain);

    // Initialize chunked phys_v2 colliders and render one warm frame.
    app.update();
    app.update();
    assert!(app.world().resource::<RuntimeTerrainCollider>().is_synced());
    {
        let mut frame = scene.as_frame_scene_with_quality(quality);
        frame.post = Some(&post);
        let _ = renderer.render_offscreen(&dev, &frame).expect("warm frame");
    }

    let run_case = |label: &str,
                    op_fn: &dyn Fn(usize) -> DeformOp,
                    app: &mut App,
                    renderer: &mut FrameRenderer| {
        let mut total_ms = Vec::with_capacity(MEASURED_ITERS);
        let mut commit_ms = Vec::with_capacity(MEASURED_ITERS);
        let mut collider_ms = Vec::with_capacity(MEASURED_ITERS);
        let mut gpu_ms = Vec::with_capacity(MEASURED_ITERS);
        let mut chunks_rebuilt_last = 0u32;

        for iter in 0..(WARMUP_ITERS + MEASURED_ITERS) {
            let op = op_fn(iter);
            let t0 = Instant::now();
            let tx = app
                .world_mut()
                .resource_mut::<TerrainDeformation>()
                .begin(DeformRegion::Full)
                .expect("begin");
            app.world_mut()
                .resource_mut::<TerrainDeformation>()
                .submit(tx, op)
                .expect("submit");
            let commit = commit_terrain_deformation(app.world_mut(), tx).expect("commit");
            let t_commit = Instant::now();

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
                let (cx, cz) = match op {
                    DeformOp::Dig { center, .. } | DeformOp::Crater { center, .. } => (center[0], center[1]),
                    _ => (0.0, 0.0),
                };
                let queries = WorldQueries {
                    world: app.world().resource::<PhysicsWorld>(),
                    layers: None,
                };
                let hit = queries
                    .raycast(Vec3::new(cx, 50.0, cz), Vec3::NEG_Y, 100.0, QueryFilter::new())
                    .expect("hit deformed 4k tile");
                assert!(
                    hit.point.y < -0.1,
                    "{label}: expected depressed raycast hit, got {}",
                    hit.point.y
                );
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
            "TERRDEFORM_4K_BENCH [{label}] tile={SIDE}x{SIDE} chunk={CHUNK_CELLS} chunks_rebuilt={chunks_rebuilt_last} \
             total_p50_ms={tot_p50:.3} total_p95_ms={tot_p95:.3} \
             cpu_commit_p50_ms={c_p50:.3} cpu_commit_p95_ms={c_p95:.3} \
             collider_p50_ms={col_p50:.3} collider_p95_ms={col_p95:.3} \
             gpu_frame_p50_ms={g_p50:.3} gpu_frame_p95_ms={g_p95:.3}"
        );
    };

    run_case(
        "1m_dig",
        &|i| {
            let offset = (i as f32 - 20.0) * 3.0;
            DeformOp::Dig {
                center: [offset, offset * 0.5],
                radius_m: 1.0,
                depth_m: 0.5,
                falloff: FalloffProfile::Quadratic,
            }
        },
        &mut app,
        &mut renderer,
    );

    run_case(
        "10m_crater_diam",
        &|i| {
            let offset = (i as f32 - 20.0) * 12.0;
            DeformOp::Crater {
                center: [offset, -offset * 0.5],
                radius_m: 5.0,
                depth_m: 2.0,
                rim_height_m: 0.4,
                falloff: FalloffProfile::Quadratic,
            }
        },
        &mut app,
        &mut renderer,
    );

    run_case(
        "10m_crater_radius",
        &|i| {
            let offset = (i as f32 - 20.0) * 24.0;
            DeformOp::Crater {
                center: [-offset, offset * 0.5],
                radius_m: 10.0,
                depth_m: 4.0,
                rim_height_m: 0.8,
                falloff: FalloffProfile::Quadratic,
            }
        },
        &mut app,
        &mut renderer,
    );
}
