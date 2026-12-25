// SPDX-License-Identifier: MPL-2.0
//! End-to-end runtime impact crater integration test (ADR-15936):
//! carves a 90 m crater into a forested terrain with virtual texturing, painted material layers,
//! scorch darkening, scatter trees, and grass density, then saves the aftermath (`RGCR` v1) and
//! reloads it into a fresh world and renderer, verifying bit-for-bit data and pixel-for-pixel
//! rendered frame identity.

use std::sync::{Arc, OnceLock};
use std::time::Instant;

use regia_app::prelude::*;
use regia_render::{
    AtmosphereParameters, AtmospherePreset, DirectionalLightUniform, FrameQuality, FrameRenderer, LabScene,
    OutdoorParams, PostSettings, RenderDevice, RenderProfile, RenderProfilePreset, SharedPassDraw,
};
use regia_terrain::{
    CdlodConfig, GrassDensityPaint, ImpactCraterParams, LayerDesc, LayerTextures, LayerWeightMap,
    MaterialParams, MinMaxPyramid, Rgba8Image, RockStyle, RuntimeScatter, ScatterClass, ScatterField,
    ScatterLibrary, ScatterMeshRef, ScatterRuntimePlugin, ScatterSet, ScatterSource, Terrain,
    TerrainCraterState, TerrainCraters, TerrainGrassHandle, TerrainHeightPatches, TerrainLayers, TerrainMap,
    TerrainMaterial, TerrainPaint, TerrainPlugin, TerrainScorchHandle, TerrainSharedDraw,
    VirtualTextureSettings, apply_crater_state, linear_to_srgb8, procedural_rock,
};

const W: u32 = 160;
const H: u32 = 90;
const N: u32 = 513;
const WORLD_M: f32 = 512.0;
const HEIGHT_SCALE: f32 = 80.0;
const HEIGHT_OFFSET: f32 = -40.0;
const CRATER_DIAMETER_M: f32 = 90.0;
const SETTLE_FRAMES: usize = 8;
const AFTER_FRAMES: usize = 24;

fn device() -> &'static RenderDevice {
    static DEVICE: OnceLock<RenderDevice> = OnceLock::new();
    DEVICE.get_or_init(|| match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU device (lavapipe?): {err}"),
    })
}

fn base_map() -> TerrainMap {
    let mut heights = Vec::with_capacity((N * N) as usize);
    for row in 0..N {
        let z = row as f32 / (N - 1) as f32 * WORLD_M - WORLD_M * 0.5;
        for col in 0..N {
            let x = col as f32 / (N - 1) as f32 * WORLD_M - WORLD_M * 0.5;
            heights.push(0.4 * (x / 47.0).sin() * (z / 53.0).cos());
        }
    }
    let raw = TerrainMap::from_heights(N, N, heights, WORLD_M, HEIGHT_SCALE, HEIGHT_OFFSET).expect("raw map");
    TerrainMap::new(&raw.to_heightfield(), WORLD_M, HEIGHT_SCALE, HEIGHT_OFFSET).expect("quantized map")
}

fn three_layer_stack() -> TerrainLayers {
    TerrainLayers {
        layers: vec![
            LayerDesc {
                name: "forest_floor".into(),
                albedo: [0.22, 0.36, 0.16],
                roughness: 0.9,
                slope_min: 0.0,
                slope_max: 1.6,
                altitude_min: -100.0,
                altitude_max: 100.0,
                ..LayerDesc::ground()
            },
            LayerDesc {
                name: "scorched_earth".into(),
                albedo: [0.07, 0.06, 0.06],
                roughness: 0.95,
                slope_min: 0.0,
                slope_max: 1.6,
                altitude_min: -100.0,
                altitude_max: 100.0,
                ..LayerDesc::ground()
            },
            LayerDesc {
                name: "ejecta_rubble".into(),
                albedo: [0.48, 0.42, 0.35],
                roughness: 0.92,
                slope_min: 0.0,
                slope_max: 1.6,
                altitude_min: -100.0,
                altitude_max: 100.0,
                ..LayerDesc::ground()
            },
        ],
        ..Default::default()
    }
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

fn build_draw(
    map: TerrainMap,
    layers: &TerrainLayers,
    initial_paint: &LayerWeightMap,
    use_vt: bool,
) -> TerrainSharedDraw {
    let mut draw = TerrainSharedDraw::new(device(), map, layers, CdlodConfig::default(), 3).expect("draw");
    draw.set_painted_weights(Some(initial_paint))
        .expect("initial painted weights");
    draw.set_material(
        &TerrainMaterial {
            layers: vec![
                Some(solid_layer([0.22, 0.36, 0.16])),
                Some(solid_layer([0.07, 0.06, 0.06])),
                Some(solid_layer([0.48, 0.42, 0.35])),
            ],
            macro_set: None,
            params: MaterialParams::default(),
        },
        &[],
    )
    .expect("material");
    if use_vt {
        draw.set_virtual_texture(Some(VirtualTextureSettings {
            lod0_texel_m: 0.25,
            page_texels: 32,
            atlas_slots: 24,
            near_m: 0.0,
            bakes_per_frame: 400,
            rebakes_per_frame: 0,
            stochastic_lod: false,
            ..VirtualTextureSettings::default()
        }))
        .expect("vt");
    }
    draw
}

fn build_scatter(map: Arc<TerrainMap>) -> ScatterField {
    let set = ScatterSet {
        classes: vec![ScatterClass {
            name: "forest_trees".into(),
            meshes: vec![ScatterMeshRef {
                mesh: "tree_trunk".into(),
                weight: 1.0,
                min_scale: 0.9,
                max_scale: 1.1,
                scale_bias: 1.0,
            }],
            cell_size: 8.0,
            density: 1.0,
            align_to_normal: 0.0,
            fade_start: 220.0,
            fade_end: 260.0,
            ..ScatterClass::default()
        }],
        ..ScatterSet::default()
    };
    let mut library = ScatterLibrary::new();
    library.insert(
        "tree_trunk".into(),
        procedural_rock(7, RockStyle::angular([0.6, 5.0, 0.6])),
    );
    let mut field = ScatterField::new(&set, ScatterSource::new(map), &library, 1).expect("scatter field");
    field.set_background_streaming(false);
    field.set_resit_budget(usize::MAX);
    field.update([0.0, 20.0, 0.0]);
    field
}

fn build_app_and_renderer(
    map: TerrainMap,
    layers: TerrainLayers,
    use_vt: bool,
) -> (App, Entity, FrameRenderer, regia_terrain::TerrainVtHandle) {
    let paint = LayerWeightMap::new(map.width(), map.height(), layers.count() as u32).expect("paint");
    let draw = build_draw(map.clone(), &layers, &paint, use_vt);
    let patches_handle = draw.height_patches_handle();
    let scorch_handle = draw.scorch_handle();
    let paint_handle = draw.paint_patches_handle();
    let grass_handle = TerrainGrassHandle::new_linked();
    let vt_handle = draw.vt_handle();

    let mut renderer = FrameRenderer::new();
    renderer.set_outdoor(OutdoorParams {
        planet: AtmosphereParameters::from_preset(AtmospherePreset::Airless),
        ..OutdoorParams::default()
    });
    renderer.set_shared_draw(Some(Box::new(draw) as Box<dyn SharedPassDraw + Send + Sync>));

    let scatter = build_scatter(Arc::new(map.clone()));
    let grass_paint = GrassDensityPaint::new(128).expect("grass paint");
    let minmax = MinMaxPyramid::build(&map, 3).expect("pyramid");

    let mut app = App::new();
    app.add_plugins((TerrainPlugin, ScatterRuntimePlugin));
    app.insert_resource(patches_handle);
    app.insert_resource(scorch_handle);
    app.insert_resource(paint_handle);
    app.insert_resource(grass_handle);
    app.insert_resource(RuntimeScatter::new(scatter));
    let entity = app
        .world_mut()
        .spawn((
            Terrain {
                map,
                cdlod: CdlodConfig::default(),
                root_level: 3,
                minmax,
                layers,
                holes: None,
                water: None,
            },
            TerrainPaint(paint),
            grass_paint,
        ))
        .id();
    (app, entity, renderer, vt_handle)
}

fn crater_scene() -> (LabScene, PostSettings, FrameQuality) {
    let post = PostSettings {
        exposure_ev: 12.0,
        ..PostSettings::golden_deterministic()
    };
    let scene = LabScene {
        width: W,
        height: H,
        eye: [0.0, 95.0, -175.0],
        target: [0.0, -5.0, 0.0],
        fov_y: 0.78,
        near: 0.5,
        far: 2000.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: true,
        exposure_ev: 12.0,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(post.clone()),
        directional: DirectionalLightUniform::new([-0.4, -0.75, 0.35], [1.0, 1.0, 1.0], 20_000.0),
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
    (scene, post, quality)
}

fn render_one(
    renderer: &mut FrameRenderer,
    scene: &LabScene,
    post: &PostSettings,
    quality: FrameQuality,
) -> Vec<u8> {
    let mut frame = scene.as_frame_scene_with_quality(quality);
    frame.post = Some(post);
    renderer.render_offscreen(device(), &frame).expect("frame").pixels
}

fn mean_luma_roi(pixels: &[u8], x0: u32, y0: u32, x1: u32, y1: u32) -> f64 {
    let mut sum = 0.0f64;
    let mut count = 0u64;
    for y in y0..y1 {
        for x in x0..x1 {
            let idx = ((y * W + x) * 4) as usize;
            let px = &pixels[idx..idx + 4];
            sum += 0.2126 * f64::from(px[0]) + 0.7152 * f64::from(px[1]) + 0.0722 * f64::from(px[2]);
            count += 1;
        }
    }
    sum / count.max(1) as f64
}

fn diff_channels(a: &[u8], b: &[u8]) -> (u32, usize) {
    a.iter()
        .zip(b)
        .map(|(x, y)| u32::from(x.abs_diff(*y)))
        .fold((0u32, 0usize), |(m, n), d| (m.max(d), n + usize::from(d > 0)))
}

#[test]
fn ninety_meter_crater_carves_with_scorch_paint_foliage_blowdown_grass_and_identical_reload() {
    let use_vt = device()
        .device
        .features()
        .contains(wgpu::Features::SHADER_EARLY_DEPTH_TEST);
    let map0 = base_map();
    let layers = three_layer_stack();
    let (mut app, entity, mut renderer, vt_handle) =
        build_app_and_renderer(map0.clone(), layers.clone(), use_vt);
    let (scene, post, quality) = crater_scene();

    let pre_models = app
        .world_mut()
        .resource_mut::<RuntimeScatter>()
        .field_mut()
        .instance_models();
    assert!(
        pre_models.len() > 500,
        "need dense forest: got {}",
        pre_models.len()
    );

    // Settle renderer / VT before impact.
    let mut pre_pixels = Vec::new();
    for _ in 0..SETTLE_FRAMES {
        app.update();
        pre_pixels = render_one(&mut renderer, &scene, &post, quality);
    }

    // Configure 90 m impact crater with interior + ejecta material paint, scorch, foliage blowdown and grass clear.
    let mut params = ImpactCraterParams::from_diameter([0.0, 0.0], CRATER_DIAMETER_M);
    params.crater_material_layer = Some(1);
    params.ejecta_material_layer = Some(2);
    params.seed = 42;

    // Budget carving across frames so no single frame evaluates the full footprint at once.
    app.world_mut()
        .resource_mut::<TerrainCraters>()
        .set_samples_per_frame(8_192);
    app.world_mut()
        .resource::<TerrainHeightPatches>()
        .set_budget(8_192);
    {
        let terrain = app.world().get::<Terrain>(entity).expect("terrain").clone();
        app.world_mut()
            .resource_mut::<TerrainCraters>()
            .enqueue(&terrain, params)
            .expect("enqueue");
    }

    let mut carve_frames = 0usize;
    let mut max_ecs_ms = 0.0f64;
    let mut max_render_ms = 0.0f64;
    let mut flushes_during_carve = 0usize;
    loop {
        let t0 = Instant::now();
        app.update();
        let ecs_ms = t0.elapsed().as_secs_f64() * 1_000.0;
        let t1 = Instant::now();
        let _ = render_one(&mut renderer, &scene, &post, quality);
        let render_ms = t1.elapsed().as_secs_f64() * 1_000.0;
        max_ecs_ms = max_ecs_ms.max(ecs_ms);
        max_render_ms = max_render_ms.max(render_ms);
        carve_frames += 1;
        if let Some(st) = vt_handle.stats()
            && st.flushed
        {
            flushes_during_carve += 1;
        }
        let craters_idle = app.world().resource::<TerrainCraters>().is_idle();
        let patches_idle = app.world().resource::<TerrainHeightPatches>().is_idle();
        if craters_idle && patches_idle {
            break;
        }
        assert!(carve_frames < 128, "budgeted carve did not converge");
    }
    assert!(
        carve_frames >= 2,
        "90 m crater with 8192 budget must spread across multiple frames: took {carve_frames}"
    );
    assert_eq!(
        flushes_during_carve, 0,
        "crater carve must never flush the VT cache"
    );

    // Let VT feedback settle after carve completion.
    let mut live_pixels = Vec::new();
    let mut steady_render_ms = 0.0f64;
    for i in 0..AFTER_FRAMES {
        app.update();
        let t0 = Instant::now();
        live_pixels = render_one(&mut renderer, &scene, &post, quality);
        if i + 1 == AFTER_FRAMES {
            steady_render_ms = t0.elapsed().as_secs_f64() * 1_000.0;
        }
    }

    println!(
        "[impact_crater] 90 m crater budgeted carve: frames={carve_frames}, max_ecs_ms={max_ecs_ms:.3}, max_render_ms={max_render_ms:.3}, steady_render_ms={steady_render_ms:.3}, vt={use_vt}"
    );

    // 1. Verify height profile: deep bowl, raised rim, tapered ejecta, untouched far field.
    let terrain = app.world().get::<Terrain>(entity).expect("terrain");
    let pre_center = map0.sample_bilinear(0.0, 0.0);
    let post_center = terrain.map.sample_bilinear(0.0, 0.0);
    assert!(
        post_center < pre_center - 15.0,
        "bowl floor must drop ~18 m: pre={pre_center} post={post_center}"
    );
    let rim_samples = [
        [params.radius_m, 0.0],
        [-params.radius_m, 0.0],
        [0.0, params.radius_m],
        [0.0, -params.radius_m],
    ];
    let mean_rim_delta: f32 = rim_samples
        .iter()
        .map(|&[x, z]| terrain.map.sample_bilinear(x, z) - map0.sample_bilinear(x, z))
        .sum::<f32>()
        / rim_samples.len() as f32;
    assert!(
        mean_rim_delta > 1.5,
        "raised rim crest must stand above pre-impact ground: mean_rim_delta={mean_rim_delta}"
    );
    let far_delta = (terrain.map.sample_bilinear(200.0, 200.0) - map0.sample_bilinear(200.0, 200.0)).abs();
    assert!(
        far_delta < 1e-4,
        "far terrain must be untouched: delta={far_delta}"
    );

    // 2. Verify material layer paint changes in bowl (layer 1) and ejecta (layer 2), untouched outside.
    let paint = &app.world().get::<TerrainPaint>(entity).expect("paint").0;
    let center_c = N / 2;
    assert!(
        paint.get(1, center_c, center_c) > 200,
        "crater interior must paint scorched_earth layer 1: got {}",
        paint.get(1, center_c, center_c)
    );
    let rim_c = center_c + 48;
    assert!(
        paint.get(2, rim_c, center_c) > 80,
        "rim/ejecta ring must paint ejecta_rubble layer 2: got {}",
        paint.get(2, rim_c, center_c)
    );
    assert_eq!(
        (paint.get(0, 10, 10), paint.get(1, 10, 10), paint.get(2, 10, 10)),
        (0, 0, 0),
        "untouched corner stays unpainted (procedural forest_floor)"
    );

    // 3. Verify scorch handle and rendered pixel darkening inside the crater bowl ROI.
    let scorches = app.world().resource::<TerrainScorchHandle>().list();
    assert_eq!(scorches.marks.len(), 1);
    let (crater_max, crater_px) = diff_channels(&pre_pixels, &live_pixels);
    let bowl_before = mean_luma_roi(&pre_pixels, W / 2 - 16, H / 2 - 10, W / 2 + 16, H / 2 + 10);
    let bowl_after = mean_luma_roi(&live_pixels, W / 2 - 16, H / 2 - 10, W / 2 + 16, H / 2 + 10);
    println!(
        "[impact_crater] pixels changed: max={crater_max}, channels={crater_px}, bowl ROI luma {bowl_before:.2} -> {bowl_after:.2}"
    );
    assert!(crater_px > 200, "crater must visibly change the rendered frame");
    assert!(
        bowl_after < bowl_before - 5.0,
        "scorch + charred interior should darken crater bowl ROI: {bowl_before:.2} -> {bowl_after:.2}"
    );

    // 4. Verify scatter foliage removal inside clear_radius and radial outward flattening in blowdown ring.
    let post_models = app
        .world_mut()
        .resource_mut::<RuntimeScatter>()
        .field_mut()
        .instance_models();
    assert!(
        post_models.len() < pre_models.len(),
        "inner trees must be removed: {} -> {}",
        pre_models.len(),
        post_models.len()
    );
    let mut blowdown_checked = 0usize;
    let mut far_checked = 0usize;
    let full_outer = params.foliage_clear_radius_m
        + (params.foliage_blowdown_radius_m - params.foliage_clear_radius_m)
            * params.foliage_blowdown_full_frac;
    for m in &post_models {
        let px = m[3][0];
        let pz = m[3][2];
        let dist = px.hypot(pz);
        assert!(
            dist > params.foliage_clear_radius_m - 1e-3,
            "tree survived inside clear radius {dist} <= {}",
            params.foliage_clear_radius_m
        );
        if dist > params.foliage_clear_radius_m + 1.0 && dist < full_outer - 1.0 {
            let ux = m[1][0];
            let uy = m[1][1];
            let uz = m[1][2];
            let ulen = (ux * ux + uy * uy + uz * uz).sqrt().max(1e-6);
            let (nx, ny, nz) = (ux / ulen, uy / ulen, uz / ulen);
            let radial_dot = nx * (px / dist) + nz * (pz / dist);
            assert!(
                radial_dot > 0.80 && ny < 0.35,
                "tree in blowdown ring at r={dist:.1} must lie flat radially outward: dot={radial_dot:.3} up.y={ny:.3}"
            );
            blowdown_checked += 1;
        } else if dist > params.foliage_blowdown_radius_m + 20.0 {
            assert!(
                pre_models.contains(m),
                "far tree at r={dist:.1} must keep exact pre-impact transform"
            );
            far_checked += 1;
        }
    }
    assert!(
        blowdown_checked >= 20,
        "expected >= 20 blown-down trees, got {blowdown_checked}"
    );
    assert!(
        far_checked >= 50,
        "expected >= 50 untouched far trees, got {far_checked}"
    );

    // 5. Verify grass density clearing inside crater and untouched outside.
    let grass_paint = app.world().get::<GrassDensityPaint>(entity).expect("grass");
    let center_grass = grass_paint.sample(0.0, 0.0, WORLD_M);
    let far_grass = grass_paint.sample(210.0, 210.0, WORLD_M);
    assert!(
        center_grass < 0.02,
        "grass inside crater must be cleared: {center_grass}"
    );
    assert!(
        far_grass > 0.98,
        "grass outside crater must stay dense: {far_grass}"
    );

    // 6. Save aftermath to unique temp file and reload into a brand-new world & renderer.
    let state = {
        let terrain = app.world().get::<Terrain>(entity).expect("terrain");
        let paint = app.world().get::<TerrainPaint>(entity).map(|p| &p.0);
        app.world()
            .resource::<TerrainCraters>()
            .snapshot_state(terrain, paint)
            .expect("snapshot")
    };
    let saved_digest = state.digest();
    let dir = regia_test_utils::unique_temp_dir("impact_crater_gpu_reload");
    let file = dir.join("aftermath.crater.bin");
    let bytes = state.to_bytes().expect("encode");
    std::fs::write(&file, &bytes).expect("write");

    let decoded = TerrainCraterState::from_bytes(&std::fs::read(&file).expect("read")).expect("decode");
    assert_eq!(decoded.digest(), saved_digest);

    let (mut fresh_app, fresh_entity, mut fresh_renderer, fresh_vt) =
        build_app_and_renderer(map0, layers.clone(), use_vt);
    apply_crater_state(fresh_app.world_mut(), &decoded, true).expect("reload");

    // Verify bit-for-bit identical CPU state.
    let live_heights: Vec<u32> = app
        .world()
        .get::<Terrain>(entity)
        .expect("t")
        .map
        .heights()
        .iter()
        .map(|h| h.to_bits())
        .collect();
    let fresh_heights: Vec<u32> = fresh_app
        .world()
        .get::<Terrain>(fresh_entity)
        .expect("t")
        .map
        .heights()
        .iter()
        .map(|h| h.to_bits())
        .collect();
    assert_eq!(
        fresh_heights, live_heights,
        "reloaded heights must match bit for bit"
    );
    assert_eq!(
        fresh_app.world().get::<TerrainPaint>(fresh_entity).expect("p").0,
        app.world().get::<TerrainPaint>(entity).expect("p").0,
        "reloaded material paint must match bit for bit"
    );
    assert_eq!(
        fresh_app.world().resource::<TerrainScorchHandle>().list(),
        app.world().resource::<TerrainScorchHandle>().list(),
        "reloaded scorch list must match bit for bit"
    );
    assert_eq!(
        fresh_app
            .world_mut()
            .resource_mut::<RuntimeScatter>()
            .field_mut()
            .instance_models(),
        post_models,
        "reloaded scatter instances must match bit for bit"
    );
    assert_eq!(
        fresh_app
            .world()
            .get::<GrassDensityPaint>(fresh_entity)
            .expect("g")
            .texels(),
        app.world().get::<GrassDensityPaint>(entity).expect("g").texels(),
        "reloaded grass density must match bit for bit"
    );

    // Render fresh reloaded aftermath and verify:
    // 1. Every VT page resident in both the live incremental dirty-rect run and the fresh reload
    //    is bit-for-bit identical (0 differing common pages), proving dirty-rect GPU splat mips,
    //    height mips, and in-place VT rebakes match a cold upload exactly.
    // 2. A fresh reload from the saved RGCR state produces a pixel-for-pixel identical frame
    //    compared to a cold draw constructed directly from the carved map, paint, and scorches.
    let mut fresh_pixels = Vec::new();
    let total_live_frames = SETTLE_FRAMES + carve_frames + AFTER_FRAMES;
    for _ in 0..total_live_frames {
        fresh_app.update();
        fresh_pixels = render_one(&mut fresh_renderer, &scene, &post, quality);
    }

    if use_vt {
        let mut common_pages = 0usize;
        let mut differing_pages = 0usize;
        for page in vt_handle.resident_pages() {
            if let (Ok(a), Ok(b)) = (
                vt_handle.read_page(page.0, page.1, page.2),
                fresh_vt.read_page(page.0, page.1, page.2),
            ) {
                common_pages += 1;
                if a != b {
                    differing_pages += 1;
                }
            }
        }
        println!("[impact_crater] common VT pages={common_pages}, differing={differing_pages}");
        assert!(
            common_pages >= 20,
            "expected >= 20 common VT pages, got {common_pages}"
        );
        assert_eq!(
            differing_pages, 0,
            "live incremental dirty-rect VT pages must match reloaded pages bit for bit"
        );
    } else {
        let (reload_max, reload_px) = diff_channels(&live_pixels, &fresh_pixels);
        assert_eq!(
            (reload_max, reload_px),
            (0, 0),
            "reloaded non-VT frame must match live-carved frame pixel for pixel"
        );
    }

    // Compare fresh reload against a cold renderer initialized directly from the carved state.
    let carved_map = app.world().get::<Terrain>(entity).expect("terrain").map.clone();
    let carved_paint = app.world().get::<TerrainPaint>(entity).expect("paint").0.clone();
    let carved_scorches = app.world().resource::<TerrainScorchHandle>().list();
    let mut cold_draw = build_draw(carved_map, &layers, &carved_paint, use_vt);
    cold_draw.set_scorch(&carved_scorches);
    let mut cold_renderer = FrameRenderer::new();
    cold_renderer.set_outdoor(OutdoorParams {
        planet: AtmosphereParameters::from_preset(AtmospherePreset::Airless),
        ..OutdoorParams::default()
    });
    cold_renderer.set_shared_draw(Some(Box::new(cold_draw) as Box<dyn SharedPassDraw + Send + Sync>));
    let mut cold_pixels = Vec::new();
    for _ in 0..total_live_frames {
        cold_pixels = render_one(&mut cold_renderer, &scene, &post, quality);
    }
    let (cold_max, cold_px) = diff_channels(&fresh_pixels, &cold_pixels);
    let (live_max, live_px) = diff_channels(&live_pixels, &fresh_pixels);
    println!(
        "[impact_crater] reloaded vs cold diff: max={cold_max}, channels={cold_px}; \
         live vs reloaded diff: max={live_max}, channels={live_px}"
    );
    assert_eq!(
        (cold_max, cold_px),
        (0, 0),
        "reloaded aftermath frame must match a cold build of the carved terrain pixel for pixel"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ninety_meter_crater_1025_frame_budget_telemetry_and_parity() {
    let n = 1025u32;
    let world_m = 1024.0f32;
    let raw = TerrainMap::from_heights(n, n, vec![0.0; (n * n) as usize], world_m, 80.0, -40.0).expect("map");
    let map0 = TerrainMap::new(&raw.to_heightfield(), world_m, 80.0, -40.0).expect("quantized");
    let layers = three_layer_stack();
    let mut params = ImpactCraterParams::from_diameter([0.0, 0.0], CRATER_DIAMETER_M);
    params.crater_material_layer = Some(1);
    params.ejecta_material_layer = Some(2);
    params.seed = 7;

    let run_budget = |budget: u32| -> (usize, f64, f64, u64) {
        let mut app = App::new();
        app.add_plugins(TerrainPlugin);
        let paint = LayerWeightMap::new(n, n, 3).expect("paint");
        let minmax = MinMaxPyramid::build(&map0, 4).expect("pyramid");
        let entity = app
            .world_mut()
            .spawn((
                Terrain {
                    map: map0.clone(),
                    cdlod: CdlodConfig::default(),
                    root_level: 4,
                    minmax,
                    layers: layers.clone(),
                    holes: None,
                    water: None,
                },
                TerrainPaint(paint),
            ))
            .id();
        app.world_mut()
            .resource_mut::<TerrainCraters>()
            .set_samples_per_frame(budget);
        app.world_mut()
            .resource::<TerrainHeightPatches>()
            .set_budget(budget);
        {
            let terrain = app.world().get::<Terrain>(entity).expect("terrain").clone();
            app.world_mut()
                .resource_mut::<TerrainCraters>()
                .enqueue(&terrain, params)
                .expect("enqueue");
        }
        let mut frames = 0usize;
        let mut max_ms = 0.0f64;
        let mut total_ms = 0.0f64;
        loop {
            let t0 = Instant::now();
            app.update();
            let ms = t0.elapsed().as_secs_f64() * 1_000.0;
            max_ms = max_ms.max(ms);
            total_ms += ms;
            frames += 1;
            if app.world().resource::<TerrainCraters>().is_idle()
                && app.world().resource::<TerrainHeightPatches>().is_idle()
            {
                break;
            }
            assert!(frames < 512, "carve did not finish");
        }
        let digest = {
            let terrain = app.world().get::<Terrain>(entity).expect("terrain");
            let paint = app.world().get::<TerrainPaint>(entity).map(|p| &p.0);
            app.world()
                .resource::<TerrainCraters>()
                .snapshot_state(terrain, paint)
                .expect("snapshot")
                .digest()
        };
        (frames, total_ms, max_ms, digest)
    };

    let (f_single, tot_single, max_single, d_single) =
        run_budget(regia_terrain::MAX_CRATER_SAMPLES_PER_FRAME);
    let (f_16k, tot_16k, max_16k, d_16k) = run_budget(16_384);
    let (f_8k, tot_8k, max_8k, d_8k) = run_budget(8_192);
    println!(
        "[impact_crater_1025] 90 m crater on 1025x1025 (1 m/sample): \
         single-frame: frames={f_single} total={tot_single:.3}ms max={max_single:.3}ms; \
         16k/frame: frames={f_16k} total={tot_16k:.3}ms max={max_16k:.3}ms; \
         8k/frame: frames={f_8k} total={tot_8k:.3}ms max={max_8k:.3}ms"
    );
    assert_eq!(f_single, 1);
    assert!(f_16k >= 2 && f_8k > f_16k);
    assert_eq!(
        d_single, d_16k,
        "16k/frame budgeted carve must match single-frame bit for bit"
    );
    assert_eq!(
        d_single, d_8k,
        "8k/frame budgeted carve must match single-frame bit for bit"
    );
}
