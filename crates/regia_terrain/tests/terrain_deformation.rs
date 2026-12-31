// SPDX-License-Identifier: MPL-2.0
//! Integration tests for transactional runtime terrain deformation (`TerrainDeformation`),
//! `regia_world_geom` cave/tunnel boundary coupling, cross-architecture determinism pin,
//! GPU render height tiles + VT in-place rebake, scatter re-sitting, water shoreline rebake,
//! sun cover updates, and terrain picking (ADR-16495).

use std::sync::{Arc, OnceLock};

use regia_app::prelude::*;
use regia_render::{
    AtmosphereParameters, AtmospherePreset, DirectionalLightUniform, FrameQuality, FrameRenderer, LabScene,
    OutdoorParams, PostSettings, RenderDevice, RenderProfile, RenderProfilePreset, SharedPassDraw,
};
use regia_terrain::water_body::plugin::{SHORE_REBAKE_FRAMES, TerrainWater, flush_terrain_shore};
use regia_terrain::water_body::shore::WaterShore;
use regia_terrain::water_body::{WaterPlugin, WaterSettings};
use regia_terrain::{
    CaveBoundary, CaveEntranceMm, CaveRingPinMm, CaveVolumeMm, CdlodConfig, DeformJournal, DeformOp,
    DeformRegion, DeformSnapshot, FalloffProfile, LayerDesc, LayerTextures, MaterialParams, MinMaxPyramid,
    Rgba8Image, RockStyle, RuntimeScatter, ScatterClass, ScatterField, ScatterLibrary, ScatterMeshRef,
    ScatterRuntimePlugin, ScatterSet, ScatterSource, Terrain, TerrainDeformation, TerrainLayers, TerrainMap,
    TerrainMaterial, TerrainPlugin, TerrainSharedDraw, TerrainSunCover, VirtualTextureSettings, WaterPlane,
    apply_deformation_journal, apply_deformation_snapshot, commit_terrain_deformation, linear_to_srgb8,
    procedural_rock, raycast_with_holes, restore_terrain_deformation, terrain_min_cover,
};
use regia_world_geom::WorldGeom;
use regia_world_geom::compat::layout::{
    LAYOUT_VERSION, Opening, Passage, PassageKind, SAMPLE_STEP_M, TunnelLayout,
};
use regia_world_geom::compat::sampler::{HeightGrid, TerrainSampler};
use regia_world_geom::cook::{CookInputs, GroundInput, cook};
use regia_world_geom::cooked::encode_canonical;
use regia_world_geom::passages::PassagesDocument;

fn device() -> &'static RenderDevice {
    static DEVICE: OnceLock<RenderDevice> = OnceLock::new();
    DEVICE.get_or_init(|| match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU device (lavapipe?): {err}"),
    })
}

fn flat_terrain_map(side: u32, world_m: f32, height_m: f32) -> TerrainMap {
    TerrainMap::from_heights(
        side,
        side,
        vec![height_m; (side * side) as usize],
        world_m,
        100.0,
        -50.0,
    )
    .expect("flat map")
}

/// Flat interior at `height_m` with far-corner min/max anchors so `TerrainMap` altitude range
/// remains constant across runtime digs/piles inside `[-6.0, 6.0]` (preventing a uniform key change
/// that would legitimately flush the virtual texture cache).
fn anchored_terrain_map(side: u32, world_m: f32, height_m: f32) -> TerrainMap {
    let mut heights = vec![height_m; (side * side) as usize];
    heights[0] = -6.0;
    let last = heights.len() - 1;
    heights[last] = 6.0;
    TerrainMap::from_heights(side, side, heights, world_m, 100.0, -50.0).expect("anchored map")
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

fn cook_test_cave_world_geom() -> (WorldGeom, TerrainMap) {
    // 129x129 grid over 128 m (1 m spacing), flat ground at y = 0.0 m.
    let n = 129u32;
    let width_m = 128.0f32;
    let ground = GroundInput {
        lattice_n: n,
        width_m,
        offset_m: -50.0,
        step_m: 100.0 / 65535.0,
        counts: vec![32768; (n * n) as usize],
    };
    let sampler = TerrainSampler::new(HeightGrid::square(4, vec![32768; 16]).expect("hg"), width_m)
        .with_zero_counts(32768);
    // Covered underground tube running east-west at floor y = -17 m, ceiling 11 m (roof at y = -6 m),
    // joined to an open-cut ramp climbing to the surface at x = +38 m.
    let layout = TunnelLayout {
        map_id: "terrdeform_cave_test".into(),
        version: LAYOUT_VERSION,
        sample_step_m: SAMPLE_STEP_M,
        passages: vec![
            Passage {
                id: "main_cave".into(),
                kind: PassageKind::Tube,
                width_m: 12.0,
                ceiling_m: 11.0,
                points: vec![[-32.0, -17.0, 0.0], [-12.0, -17.0, 0.0], [4.0, -17.0, 0.0]],
            },
            Passage {
                id: "east_ramp".into(),
                kind: PassageKind::Ramp,
                width_m: 12.0,
                ceiling_m: 11.0,
                points: vec![[4.0, -17.0, 0.0], [22.0, -8.5, 0.0], [38.0, 0.0, 0.0]],
            },
        ],
        openings: vec![Opening {
            id: "east_mouth".into(),
            kind: "mine_adit".into(),
            ramp: "east_ramp".into(),
            top: [38.0, 0.0, 0.0],
        }],
        junctions: Vec::new(),
        crawlways: Vec::new(),
    };
    let passages_ron = PassagesDocument::from_layout(layout)
        .to_ron()
        .expect("passages ron");
    let doc = r#"(version: 1, ground_tile_cells: 16, layers: [(id: "cave", source: Passages(path: "p"), fills: ["east_mouth"])])"#;
    let out = cook(&CookInputs {
        document: doc.as_bytes(),
        ground: &ground,
        terrain: Some(&sampler),
        read_file: &|_| Ok(passages_ron.clone().into_bytes()),
    })
    .expect("cook cave layout");
    let canonical = encode_canonical(&out.file.canonical).expect("encode canonical");
    let geom = WorldGeom::from_canonical_bytes(&canonical).expect("load WorldGeom");
    let map = flat_terrain_map(n, width_m, 0.0);
    (geom, map)
}

#[test]
fn world_geom_cave_boundary_stops_dig_over_roof_and_preserves_entrance() {
    let (geom, mut map) = cook_test_cave_world_geom();
    let boundary = CaveBoundary::from_world_geom(&geom);
    assert!(
        !boundary.roofs.is_empty(),
        "cooked WorldGeom must expose covered cave roof triangles"
    );
    assert!(
        !boundary.ring_pins.is_empty() || !boundary.entrances.is_empty(),
        "cooked WorldGeom must expose entrance ring pins or outdoor portals"
    );

    let min_cover_m = boundary.min_cover_mm as f32 / 1000.0;
    let mut deform = TerrainDeformation::new().with_cave_boundary(boundary.clone());

    let tx = deform.begin(DeformRegion::Full).expect("begin");
    deform
        .submit(
            tx,
            DeformOp::Dig {
                center: [-12.0, 0.0],
                radius_m: 6.0,
                depth_m: 20.0,
                falloff: FalloffProfile::Flat,
            },
        )
        .expect("dig over roof");
    deform
        .submit(
            tx,
            DeformOp::Add {
                center: [36.0, 0.0],
                radius_m: 6.0,
                height_m: 10.0,
                falloff: FalloffProfile::Flat,
            },
        )
        .expect("pile at entrance");
    deform
        .submit(
            tx,
            DeformOp::Dig {
                center: [-30.0, -30.0],
                radius_m: 4.0,
                depth_m: 5.0,
                falloff: FalloffProfile::Flat,
            },
        )
        .expect("free dig");
    let commit = deform.commit_map(tx, &mut map).expect("commit");
    assert!(
        commit.cave_clamped_samples > 0,
        "cave boundary must clamp roof dig and entrance pile"
    );

    let over_roof = map.sample_bilinear(-12.0, 0.0);
    assert!(
        over_roof >= -6.0 + min_cover_m - 0.02,
        "dig punctured cave roof: height {over_roof} < roof -6.0 + min_cover {min_cover_m}"
    );

    for pin in &boundary.ring_pins {
        let x = pin.x_mm as f32 / 1000.0;
        let z = pin.z_mm as f32 / 1000.0;
        let h = map.sample_bilinear(x, z);
        assert!(
            h.abs() < 0.01,
            "mouth ring pin at ({x}, {z}) moved to {h}, tearing or sealing entrance"
        );
    }

    let free = map.sample_bilinear(-30.0, -30.0);
    assert!(
        (free + 5.0).abs() < 0.02,
        "free dig away from cave expected -5.0 m, got {free}"
    );
}

/// Cross-architecture bit-identical determinism pin (ADR-16495).
///
/// Run on both x86-64 and aarch64 (macOS):
/// `cargo test -p regia_terrain --test terrain_deformation cross_arch_deterministic_height_hash_pin`
#[test]
fn cross_arch_deterministic_height_hash_pin() {
    let mut base_heights = Vec::with_capacity(65 * 65);
    for row in 0..65u32 {
        for col in 0..65u32 {
            let h_mm = 5_000 + ((col as i32 - 32) * 37) + ((row as i32 - 32) * 29);
            base_heights.push(regia_world_geom::units::mm_to_m(0, h_mm));
        }
    }
    let base = TerrainMap::from_heights(65, 65, base_heights, 64.0, 100.0, -50.0).expect("base");
    let mut cb = CaveBoundary::new(750);
    cb.volumes
        .push(CaveVolumeMm::from_meters([-14.0, -2.0, -6.0], [-4.0, 3.0, 6.0]));
    cb.entrances.push(CaveEntranceMm::from_meters(
        [10.0, 5.0, -4.0],
        [16.0, 8.0, 4.0],
        5.0,
        2.0,
    ));
    cb.ring_pins.push(CaveRingPinMm {
        x_mm: 10_000,
        z_mm: 0,
        height_mm: 5_000,
        pin_radius_mm: 500,
    });

    let mut map = base.clone();
    let mut deform = TerrainDeformation::new().with_cave_boundary(cb.clone());

    let tx1 = deform.begin(DeformRegion::Full).expect("tx1");
    deform
        .submit(
            tx1,
            DeformOp::Dig {
                center: [-9.0, 0.0],
                radius_m: 7.5,
                depth_m: 6.0,
                falloff: FalloffProfile::Quadratic,
            },
        )
        .expect("dig");
    deform
        .submit(
            tx1,
            DeformOp::Add {
                center: [12.0, 1.0],
                radius_m: 6.0,
                height_m: 5.5,
                falloff: FalloffProfile::Cosine,
            },
        )
        .expect("add");
    deform
        .submit(
            tx1,
            DeformOp::SetHeight {
                center: [0.0, 12.0],
                radius_m: 5.5,
                target_height_m: 7.25,
                strength: 0.65,
                falloff: FalloffProfile::Linear,
            },
        )
        .expect("set");
    let _c1 = deform.commit_map(tx1, &mut map).expect("c1");

    let tx2 = deform
        .begin(DeformRegion::Circle {
            center: [0.0, -10.0],
            radius_m: 14.0,
        })
        .expect("tx2");
    deform
        .submit(
            tx2,
            DeformOp::Crater {
                center: [2.0, -10.0],
                radius_m: 8.0,
                depth_m: 3.2,
                rim_height_m: 0.9,
                falloff: FalloffProfile::Quadratic,
            },
        )
        .expect("crater");
    deform
        .submit(
            tx2,
            DeformOp::Smooth {
                center: [0.0, -10.0],
                radius_m: 11.0,
                strength: 0.6,
                iterations: 3,
                falloff: FalloffProfile::Smoothstep,
            },
        )
        .expect("smooth");
    deform
        .submit(
            tx2,
            DeformOp::Dig {
                center: [-6.0, -12.0],
                radius_m: 3.5,
                depth_m: 1.25,
                falloff: FalloffProfile::Flat,
            },
        )
        .expect("flat dig");
    let c2 = deform.commit_map(tx2, &mut map).expect("c2");

    let mut hasher = blake3::Hasher::new();
    for &h in map.heights() {
        hasher.update(&h.to_le_bytes());
    }
    let hex = hasher.finalize().to_hex().to_string();

    let journal = deform.export_journal(&map);
    let snap = deform.export_snapshot(&map);

    let mut replay_map = base.clone();
    let mut replay_deform = TerrainDeformation::new().with_cave_boundary(cb);
    let r_j = replay_deform
        .apply_journal_map(&journal, &mut replay_map)
        .expect("replay journal");
    assert_eq!(r_j.digest, c2.digest);
    assert_eq!(
        replay_map
            .heights()
            .iter()
            .map(|h| h.to_bits())
            .collect::<Vec<_>>(),
        map.heights().iter().map(|h| h.to_bits()).collect::<Vec<_>>()
    );

    let mut snap_map = base;
    let mut snap_deform = TerrainDeformation::new();
    let r_s = snap_deform
        .apply_snapshot_map(&snap, &mut snap_map)
        .expect("apply snap");
    assert_eq!(r_s.digest, c2.digest);
    assert_eq!(
        snap_map.heights().iter().map(|h| h.to_bits()).collect::<Vec<_>>(),
        map.heights().iter().map(|h| h.to_bits()).collect::<Vec<_>>()
    );

    const EXPECTED_BLAKE3: &str = "51df8e3f404fdb1014e2079ddd3e1dd26a31cf0b7af6503419adf653aa999cee";
    assert_eq!(
        hex, EXPECTED_BLAKE3,
        "cross-arch height bit hash drifted! got {hex} (state_digest={:#018x})",
        c2.digest
    );
}

#[test]
fn commit_and_restore_update_render_tiles_scatter_water_shore_suncover_and_pick() {
    let dev = device();
    let use_vt = dev
        .device
        .features()
        .contains(wgpu::Features::SHADER_EARLY_DEPTH_TEST);
    let map = anchored_terrain_map(129, 128.0, 2.0);
    let mut layers = TerrainLayers {
        layers: vec![LayerDesc::ground(), LayerDesc::ground()],
        ..Default::default()
    };
    layers.layers[0].albedo = [0.76, 0.70, 0.56];
    let mut draw =
        TerrainSharedDraw::new(dev, map.clone(), &layers, CdlodConfig::default(), 3).expect("draw");
    draw.set_material(
        &TerrainMaterial {
            layers: vec![
                Some(solid_layer([0.76, 0.70, 0.56])),
                Some(solid_layer([0.45, 0.40, 0.32])),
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
    let patches_handle = draw.height_patches_handle();
    let vt_handle = draw.vt_handle();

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
        width: 160,
        height: 90,
        eye: [0.0, 22.0, -32.0],
        target: [0.0, 0.0, 0.0],
        fov_y: 0.9,
        near: 0.2,
        far: 400.0,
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

    let render_once = |renderer: &mut FrameRenderer| {
        let mut frame = scene.as_frame_scene_with_quality(quality);
        frame.post = Some(&post);
        renderer.render_offscreen(dev, &frame).expect("frame").pixels
    };
    let mut before_frame = Vec::new();
    for _ in 0..4 {
        before_frame = render_once(&mut renderer);
    }

    let mut app = App::new();
    app.add_plugins((TerrainPlugin, ScatterRuntimePlugin, WaterPlugin));
    app.insert_resource(patches_handle);
    app.insert_resource(TerrainSunCover::default());
    app.insert_resource(WaterSettings::default());

    let mut terrain = Terrain::new(
        &map.to_heightfield(),
        128.0,
        100.0,
        -50.0,
        CdlodConfig::default(),
        3,
        layers,
    )
    .expect("terrain");
    terrain.map = map.clone();
    terrain.minmax = MinMaxPyramid::build(&terrain.map, 3).expect("pyramid");
    terrain.water = Some(WaterPlane {
        level: 0.0,
        ..WaterPlane::default()
    });
    app.world_mut().spawn(terrain);

    let set = ScatterSet {
        classes: vec![ScatterClass {
            name: "beach_rocks".into(),
            meshes: vec![ScatterMeshRef {
                mesh: "rock".into(),
                weight: 1.0,
                min_scale: 1.0,
                max_scale: 1.0,
                scale_bias: 1.0,
            }],
            cell_size: 4.0,
            density: 1.0,
            align_to_normal: 0.0,
            fade_start: 100.0,
            fade_end: 120.0,
            ..ScatterClass::default()
        }],
        ..ScatterSet::default()
    };
    let mut lib = ScatterLibrary::new();
    lib.insert(
        "rock".into(),
        procedural_rock(7, RockStyle::angular([0.5, 0.5, 0.5])),
    );
    let mut field = ScatterField::new(&set, ScatterSource::new(Arc::new(map)), &lib, 1).expect("scatter");
    field.set_background_streaming(false);
    field.set_resit_budget(usize::MAX);
    field.update([0.0, 10.0, 0.0]);
    app.insert_resource(RuntimeScatter::new(field));

    app.update();

    let base_pick = {
        let mut q = app.world_mut().query::<&Terrain>();
        let t = q.single(app.world()).expect("terrain");
        raycast_with_holes(
            &t.map,
            None,
            glam::Vec3::new(0.0, 50.0, 0.0),
            glam::Vec3::NEG_Y,
            100.0,
        )
        .expect("base pick")
        .y
    };
    assert!((base_pick - 2.0).abs() < 0.02);

    let base_shore = {
        let mut q = app
            .world_mut()
            .query_filtered::<&WaterShore, With<TerrainWater>>();
        q.single(app.world())
            .expect("water shore")
            .field
            .sample(0.0, 0.0)
            .expect("shore sample")
    };
    assert!(
        base_shore.depth < -1.5,
        "base shore should be dry: {base_shore:?}"
    );

    let scatter_min_y = |app: &mut App| -> f32 {
        let models = app
            .world_mut()
            .resource_mut::<RuntimeScatter>()
            .field_mut()
            .instance_models();
        let mut min_y = f32::INFINITY;
        for m in models {
            let x = m[3][0];
            let z = m[3][2];
            if x * x + z * z <= 25.0 {
                min_y = min_y.min(m[3][1]);
            }
        }
        min_y
    };
    let base_scatter_y = scatter_min_y(&mut app);
    assert!(
        (base_scatter_y - 2.0).abs() < 0.25,
        "base scatter y {base_scatter_y}"
    );

    // Commit a 6 m deep dig at (0, 0), radius 10 m -> center drops from +2 m to -4 m (below water level 0 m!).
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
                center: [0.0, 0.0],
                radius_m: 10.0,
                depth_m: 6.0,
                falloff: FalloffProfile::Quadratic,
            },
        )
        .expect("submit");
    let commit = commit_terrain_deformation(app.world_mut(), tx).expect("commit");
    assert!(commit.samples_changed > 0);
    assert!(commit.volume.removed_m3 > 100.0);

    app.update();

    // Consumer 1: Render height tiles + VT in-place rebake (zero full VT flushes).
    let after_frame = render_once(&mut renderer);
    assert_ne!(
        before_frame, after_frame,
        "rendered terrain pixels must change after dig"
    );
    if use_vt {
        let vt_state = vt_handle.stats().expect("vt stats");
        assert!(
            !vt_state.flushed,
            "height edit must rebake VT pages in place without full flush"
        );
    }

    // Consumer 2: Picking + SunCover immediately see carved floor at -4.0 m.
    let (dug_pick, dug_cover) = {
        let mut q = app.world_mut().query::<&Terrain>();
        let t = q.single(app.world()).expect("terrain");
        let pick = raycast_with_holes(
            &t.map,
            None,
            glam::Vec3::new(0.0, 50.0, 0.0),
            glam::Vec3::NEG_Y,
            100.0,
        )
        .expect("dug pick")
        .y;
        let cover = terrain_min_cover(t, None, [-2.0, -2.0], [2.0, 2.0], 0.0).expect("dug sun cover");
        (pick, cover)
    };
    assert!((dug_pick + 4.0).abs() < 0.05, "dug pick y {dug_pick}");
    assert!(
        dug_cover < -3.5,
        "sun cover min-height must see carved floor: {dug_cover}"
    );

    // Consumer 3: Scatter instances inside pit re-sat below 0 m.
    let dug_scatter_y = scatter_min_y(&mut app);
    assert!(
        dug_scatter_y < 0.0,
        "scatter did not re-sit into dug pit: {dug_scatter_y}"
    );

    // Consumer 4: WaterShore rebakes so dug pit below water level becomes WET.
    let flushed = flush_terrain_shore(app.world_mut());
    assert_eq!(flushed, 1);
    let dug_shore = {
        let mut q = app
            .world_mut()
            .query_filtered::<&WaterShore, With<TerrainWater>>();
        q.single(app.world())
            .expect("water shore")
            .field
            .sample(0.0, 0.0)
            .expect("dug shore sample")
    };
    assert!(
        dug_shore.depth > 3.5 && dug_shore.distance > 0.0,
        "dug pit below water level must turn wet in ShoreField: {dug_shore:?}"
    );

    // Restore back to 0 and verify automatic periodic WaterPlugin rebake + scatter + pick!
    let restore = restore_terrain_deformation(app.world_mut(), 0).expect("restore 0");
    assert_eq!(restore.point, 0);
    for _ in 0..=SHORE_REBAKE_FRAMES {
        app.update();
    }
    let restored_shore = {
        let mut q = app
            .world_mut()
            .query_filtered::<&WaterShore, With<TerrainWater>>();
        q.single(app.world())
            .expect("water shore")
            .field
            .sample(0.0, 0.0)
            .expect("restored shore sample")
    };
    assert!(
        restored_shore.depth < -1.5,
        "restored terrain must turn dry again via WaterPlugin cadence: {restored_shore:?}"
    );
    let restored_scatter_y = scatter_min_y(&mut app);
    assert!(
        (restored_scatter_y - base_scatter_y).abs() < 0.01,
        "restored scatter y {restored_scatter_y} vs base {base_scatter_y}"
    );
    let (restored_pick, restored_cover) = {
        let mut q = app.world_mut().query::<&Terrain>();
        let t = q.single(app.world()).expect("terrain");
        let pick = raycast_with_holes(
            &t.map,
            None,
            glam::Vec3::new(0.0, 50.0, 0.0),
            glam::Vec3::NEG_Y,
            100.0,
        )
        .expect("restored pick")
        .y;
        let cover = terrain_min_cover(t, None, [-2.0, -2.0], [2.0, 2.0], 0.0).expect("restored sun cover");
        (pick, cover)
    };
    assert!((restored_pick - 2.0).abs() < 0.02);
    assert!(
        (restored_cover - 2.0).abs() < 0.02,
        "restored sun cover must return to 2.0 m: {restored_cover}"
    );
    let restored_frame = render_once(&mut renderer);
    assert_ne!(
        restored_frame, after_frame,
        "restored render frame must differ from dug frame"
    );
    if use_vt {
        let vt_state = vt_handle.stats().expect("vt stats after restore");
        assert!(
            !vt_state.flushed,
            "restore must rebake VT pages in place without full flush"
        );
    }

    // Late-join journal + snapshot apply in ECS world restores exact state too.
    let mut tx_world = TerrainDeformation::new();
    let mut m = anchored_terrain_map(129, 128.0, 2.0);
    let id = tx_world.begin(DeformRegion::Full).expect("b");
    tx_world
        .submit(
            id,
            DeformOp::Add {
                center: [8.0, 8.0],
                radius_m: 4.0,
                height_m: 3.0,
                falloff: FalloffProfile::Smoothstep,
            },
        )
        .expect("s");
    let _ = tx_world.commit_map(id, &mut m).expect("c");
    let j: DeformJournal = tx_world.export_journal(&m);
    let s: DeformSnapshot = tx_world.export_snapshot(&m);
    let rep_j = apply_deformation_journal(app.world_mut(), &j).expect("apply journal");
    assert!(rep_j.samples_written > 0);
    restore_terrain_deformation(app.world_mut(), 0).expect("restore 0");
    let rep_s = apply_deformation_snapshot(app.world_mut(), &s).expect("apply snapshot");
    assert_eq!(rep_s.digest, rep_j.digest);
}
