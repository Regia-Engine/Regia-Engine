// SPDX-License-Identifier: MPL-2.0
//! GPU end-to-end acceptance tests for the far-field canopy density clipmap (ADR-16450,
//! Addendum B of ADR-16382).

use regia_render::{
    CANOPY_REBUILD_FRAMES, CanopyMediumSettings, CanopyProxyInstance, CanopySplatVoxel,
    DirectionalLightUniform, FrameQuality, FrameRenderer, LabMaterial, LabMesh, LabScene, LabVertex,
    PostSettings, RenderDevice, RenderProfile, RenderProfilePreset, SharedPassDraw,
};
use regia_terrain::{CdlodConfig, LayerDesc, TerrainLayers, TerrainMap, TerrainSharedDraw};

fn flat_terrain(width_m: f32) -> TerrainMap {
    let grid = 129u32;
    let heights = vec![0.0f32; (grid * grid) as usize];
    TerrainMap::from_heights(grid, grid, heights, width_m, 1.0, 0.0).expect("flat terrain")
}

fn floor_layers() -> TerrainLayers {
    TerrainLayers {
        layers: vec![LayerDesc {
            name: "forest floor".into(),
            albedo: [0.22, 0.19, 0.14],
            roughness: 0.9,
            slope_min: 0.0,
            slope_max: 1.6,
            altitude_min: -1000.0,
            altitude_max: 5000.0,
            blend_sharpness: 0.15,
            triplanar: false,
            ..LayerDesc::ground()
        }],
        ..TerrainLayers::default()
    }
}

/// Builds a canopy proxy slab spanning `[x0, x1] x [y0, y0 + 20] x [z0, z1]` with total LAI `lai`.
fn canopy_block(
    x_range: (f32, f32),
    y_base: f32,
    z_range: (f32, f32),
    lai: f32,
    albedo: [f32; 3],
) -> CanopyProxyInstance {
    let cell = 4.0f32;
    let rho = lai / 20.0;
    let mut splats = Vec::new();
    let ix0 = (x_range.0 / cell).floor() as i32;
    let ix1 = (x_range.1 / cell).ceil() as i32;
    let iz0 = (z_range.0 / cell).floor() as i32;
    let iz1 = (z_range.1 / cell).ceil() as i32;
    for iz in iz0..iz1 {
        let z = (iz as f32 + 0.5) * cell;
        for iy in 0..5 {
            let y = y_base + (iy as f32 + 0.5) * cell;
            for ix in ix0..ix1 {
                let x = (ix as f32 + 0.5) * cell;
                splats.push(CanopySplatVoxel::from_density([x, y, z], cell, albedo, rho));
            }
        }
    }
    CanopyProxyInstance::from_splats(splats)
}

fn srgb_luma(rgba: &[u8]) -> f32 {
    let lin = |b: u8| {
        let s = f32::from(b) / 255.0;
        if s <= 0.04045 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * lin(rgba[0]) + 0.7152 * lin(rgba[1]) + 0.0722 * lin(rgba[2])
}

fn region_mean_luma(pixels: &[u8], width: u32, x0: u32, y0: u32, x1: u32, y1: u32) -> f32 {
    let mut sum = 0.0f64;
    let mut count = 0u64;
    for y in y0..y1 {
        for x in x0..x1 {
            let idx = ((y * width + x) * 4) as usize;
            sum += f64::from(srgb_luma(&pixels[idx..idx + 4]));
            count += 1;
        }
    }
    if count == 0 {
        0.0
    } else {
        (sum / count as f64) as f32
    }
}

fn make_scene(width: u32, height: u32, eye: [f32; 3], target: [f32; 3], sun_dir: [f32; 3]) -> LabScene {
    LabScene {
        width,
        height,
        eye,
        target,
        fov_y: 45f32.to_radians(),
        near: 0.5,
        far: 4000.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: false,
        exposure_ev: 14.0,
        ambient_lux: 8_000.0,
        double_sided: false,
        post: Some(PostSettings {
            exposure_ev: 14.0,
            ..PostSettings::golden_deterministic()
        }),
        directional: DirectionalLightUniform::new(sun_dir, [1.0, 0.96, 0.90], 80_000.0),
        local_lights: Vec::new(),
        materials: Vec::new(),
        meshes: Vec::new(),
    }
}

fn desktop_high_quality() -> FrameQuality {
    let mut q = FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::DesktopHigh));
    q.render_scale_permille = 1000;
    q.taau = false;
    q.gi_probes = false;
    q.physical_atmosphere = false;
    q.volumetric_clouds = false;
    q.volumetric_fog = false;
    q
}

/// With the canopy medium disabled, rendered pixels match a baseline renderer bit-for-bit.
#[test]
fn canopy_medium_off_is_byte_identical() {
    let Ok(device) = RenderDevice::shared_headless() else {
        eprintln!("skipping canopy_medium_off_is_byte_identical: no GPU adapter");
        return;
    };
    let map = flat_terrain(2048.0);
    let scene = make_scene(160, 120, [0.0, 35.0, 0.0], [0.0, 0.0, 400.0], [0.0, -0.94, 0.34]);
    let quality = desktop_high_quality();
    let frame = scene.as_frame_scene_with_quality(quality);

    let mut base_r = FrameRenderer::new();
    let draw_a = TerrainSharedDraw::new(&device, map.clone(), &floor_layers(), CdlodConfig::default(), 4)
        .expect("terrain a");
    base_r.set_shared_draw(Some(Box::new(draw_a) as Box<dyn SharedPassDraw + Send + Sync>));
    let base_out = base_r.render_offscreen(&device, &frame).expect("base render");

    let mut off_r = FrameRenderer::new();
    let draw_b =
        TerrainSharedDraw::new(&device, map, &floor_layers(), CdlodConfig::default(), 4).expect("terrain b");
    off_r.set_shared_draw(Some(Box::new(draw_b) as Box<dyn SharedPassDraw + Send + Sync>));
    off_r.set_canopy_proxies(vec![canopy_block(
        (-200.0, 200.0),
        4.0,
        (100.0, 800.0),
        4.0,
        [0.10, 0.24, 0.05],
    )]);
    off_r.set_canopy_medium(CanopyMediumSettings {
        enabled: false,
        levels: 2,
    });
    let off_out = off_r.render_offscreen(&device, &frame).expect("off render");

    assert_eq!(
        base_out.pixels, off_out.pixels,
        "off state must be byte-identical"
    );
    assert_eq!(off_r.canopy_medium_state().bytes, 0);
}

/// At 600 m (past the sun cascades) under noon sun, the forest floor under canopy darkens to
/// at most 0.6x the mean luminance of an adjacent clearing.
#[test]
fn clearing_contrast_at_600m_darkens_forest_floor() {
    let Ok(device) = RenderDevice::shared_headless() else {
        eprintln!("skipping clearing_contrast_at_600m_darkens_forest_floor: no GPU adapter");
        return;
    };
    let map = flat_terrain(2400.0);
    // Camera at origin looking toward z = +600 m: in right-handed coordinates (+Y up, +Z forward),
    // screen-left is +X (forest canopy) and screen-right is -X (open clearing).
    let scene = make_scene(256, 160, [0.0, 80.0, 0.0], [0.0, 0.0, 600.0], [0.05, -0.99, 0.13]);
    let quality = desktop_high_quality();
    let frame = scene.as_frame_scene_with_quality(quality);

    let mut renderer = FrameRenderer::new();
    renderer.set_sun_shadow_range(Some(300.0));
    let draw =
        TerrainSharedDraw::new(&device, map, &floor_layers(), CdlodConfig::default(), 4).expect("terrain");
    renderer.set_shared_draw(Some(Box::new(draw) as Box<dyn SharedPassDraw + Send + Sync>));

    // Before: canopy medium off.
    let before = renderer.render_offscreen(&device, &frame).expect("before");
    let before_forest = region_mean_luma(&before.pixels, before.width, 32, 72, 108, 96);
    let before_clearing = region_mean_luma(&before.pixels, before.width, 148, 72, 224, 96);
    let before_ratio = before_forest / before_clearing.max(1e-6);

    // After: canopy medium on over screen-left half (+20..+400 m in X, 350..900 m in Z, LAI 4).
    renderer.set_canopy_proxies(vec![canopy_block(
        (20.0, 400.0),
        4.0,
        (350.0, 900.0),
        4.0,
        [0.10, 0.24, 0.05],
    )]);
    renderer.set_canopy_medium(CanopyMediumSettings {
        enabled: true,
        levels: 2,
    });
    let mut after = before;
    for _ in 0..=CANOPY_REBUILD_FRAMES {
        after = renderer.render_offscreen(&device, &frame).expect("after");
    }
    let state = renderer.canopy_medium_state();
    assert!(state.enabled);
    assert_eq!(state.levels, 2);
    assert_eq!(state.rebuild_remaining_frames, 0);

    let after_forest = region_mean_luma(&after.pixels, after.width, 32, 72, 108, 96);
    let after_clearing = region_mean_luma(&after.pixels, after.width, 148, 72, 224, 96);
    let after_ratio = after_forest / after_clearing.max(1e-6);
    eprintln!(
        "clearing_contrast_at_600m: before_ratio={before_ratio:.4} (forest={before_forest:.4}, clearing={before_clearing:.4}), \
         after_ratio={after_ratio:.4} (forest={after_forest:.4}, clearing={after_clearing:.4}), bytes={}",
        state.bytes
    );
    assert!(
        before_ratio > 0.90,
        "without canopy medium both halves should match: {before_ratio:.4}"
    );
    assert!(
        after_ratio <= 0.60,
        "forest floor at 600 m must be <= 0.60x clearing luminance, got {after_ratio:.4}"
    );
}

/// Sliding the camera 300 m incrementally fills only incremental slabs (no full rebuild) and
/// keeps the rendered forest floor dark and pop-free.
#[test]
fn gpu_sliding_300m_tracks_camera_without_full_rebuild() {
    let Ok(device) = RenderDevice::shared_headless() else {
        eprintln!("skipping gpu_sliding_300m_tracks_camera_without_full_rebuild: no GPU adapter");
        return;
    };
    let map = flat_terrain(2400.0);
    let quality = desktop_high_quality();
    let mut renderer = FrameRenderer::new();
    renderer.set_sun_shadow_range(Some(300.0));
    let draw =
        TerrainSharedDraw::new(&device, map, &floor_layers(), CdlodConfig::default(), 4).expect("terrain");
    renderer.set_shared_draw(Some(Box::new(draw) as Box<dyn SharedPassDraw + Send + Sync>));
    renderer.set_canopy_proxies(vec![canopy_block(
        (-200.0, 900.0),
        4.0,
        (-200.0, 200.0),
        3.5,
        [0.10, 0.25, 0.05],
    )]);
    renderer.set_canopy_medium(CanopyMediumSettings {
        enabled: true,
        levels: 2,
    });

    // Settle initial build at x = 0.
    let base_scene = make_scene(128, 96, [0.0, 30.0, 0.0], [500.0, 0.0, 0.0], [0.0, -0.94, 0.34]);
    let base_frame = base_scene.as_frame_scene_with_quality(quality);
    for _ in 0..=CANOPY_REBUILD_FRAMES {
        renderer.render_offscreen(&device, &base_frame).expect("settle");
    }
    let init_rebuild_frame = renderer.canopy_medium_state().last_rebuild_frame;

    // Slide 300 m in 4 m steps (75 frames): every step should slide incrementally, never
    // triggering a full rebuild, and keep the far floor luminance steady.
    let mut prev_luma: Option<f32> = None;
    let mut total_slabs = 0u32;
    for step in 1..=75 {
        let x = step as f32 * 4.0;
        let scene = make_scene(128, 96, [x, 30.0, 0.0], [x + 500.0, 0.0, 0.0], [0.0, -0.94, 0.34]);
        let frame = scene.as_frame_scene_with_quality(quality);
        let out = renderer.render_offscreen(&device, &frame).expect("slide");
        let st = renderer.canopy_medium_state();
        assert_eq!(
            st.last_rebuild_frame, init_rebuild_frame,
            "incremental 4 m slide must not trigger a full rebuild at step {step}"
        );
        assert_eq!(st.rebuild_remaining_frames, 0);
        total_slabs += st.slabs_filled_this_frame;
        let luma = region_mean_luma(&out.pixels, out.width, 40, 48, 88, 72);
        if let Some(prev) = prev_luma {
            assert!(
                (luma - prev).abs() < 0.05,
                "slide luminance popped at step {step}: prev={prev:.4}, cur={luma:.4}"
            );
        }
        prev_luma = Some(luma);
    }
    assert!(
        total_slabs >= 70,
        "expected incremental slabs over 300 m slide, got {total_slabs}"
    );
}

/// Cascade-end no-seam test (Addendum B § 6): continuous forest floor from 0 to 1 km under 30°
/// sun with a 300 m cascade range. Without the canopy medium, the floor jumps brightly at the
/// cascade end; with the canopy medium active, luminance between 0.9x (270 m) and 1.1x (330 m)
/// of the cascade range stays continuous (step <= 10%).
#[test]
fn cascade_end_no_seam_at_30deg_sun() {
    let Ok(device) = RenderDevice::shared_headless() else {
        eprintln!("skipping cascade_end_no_seam_at_30deg_sun: no GPU adapter");
        return;
    };
    let map = flat_terrain(2400.0);
    // Sun at 30° elevation from -X casting shadow across x = 0 on the ground.
    let sun_dir = [0.866_025_4, -0.5, 0.0];
    let mut scene = make_scene(256, 256, [0.0, 20.0, 0.0], [0.0, 0.0, 300.0], sun_dir);
    scene.fov_y = 12f32.to_radians();
    scene.double_sided = true;
    // Overhead shadow-casting canopy slab at y = 36 m (above the 12° view frustum out to 350 m)
    // so CSM shadows the floor inside 0..300 m matching the LAI 4 canopy beyond.
    scene.materials.push(LabMaterial {
        base_color: [0.10, 0.24, 0.05, 1.0],
        roughness: 0.9,
        ..LabMaterial::default()
    });
    let mut slab = LabMesh::unskinned();
    slab.material = 0;
    slab.vertices = vec![
        LabVertex::from_pos_normal_uv([-240.0, 36.0, -50.0], [0.0, 1.0, 0.0], [0.0, 0.0]),
        LabVertex::from_pos_normal_uv([140.0, 36.0, -50.0], [0.0, 1.0, 0.0], [1.0, 0.0]),
        LabVertex::from_pos_normal_uv([140.0, 36.0, 360.0], [0.0, 1.0, 0.0], [1.0, 1.0]),
        LabVertex::from_pos_normal_uv([-240.0, 36.0, 360.0], [0.0, 1.0, 0.0], [0.0, 1.0]),
    ];
    slab.indices = vec![0, 2, 1, 0, 3, 2];
    scene.meshes.push(slab);

    let quality = desktop_high_quality();
    let frame = scene.as_frame_scene_with_quality(quality);

    let mut renderer = FrameRenderer::new();
    renderer.set_sun_shadow_range(Some(300.0));
    let draw =
        TerrainSharedDraw::new(&device, map, &floor_layers(), CdlodConfig::default(), 4).expect("terrain");
    renderer.set_shared_draw(Some(Box::new(draw) as Box<dyn SharedPassDraw + Send + Sync>));

    // Sample bands at z = 270 m (0.9x cascade end -> y ~ 137) and z = 330 m (1.1x -> y ~ 121).
    let off = renderer.render_offscreen(&device, &frame).expect("off");
    let off_near = region_mean_luma(&off.pixels, off.width, 96, 134, 160, 140);
    let off_far = region_mean_luma(&off.pixels, off.width, 96, 118, 160, 124);

    // Enable canopy medium with a dense closed canopy over [-240, 140] x [36, 56] x [-50, 900]
    // matching the opaque shadow-casting slab (tau = 0.5 * 7.0 / sin 30 deg = 7.0 -> T = 0).
    renderer.set_canopy_proxies(vec![canopy_block(
        (-240.0, 140.0),
        36.0,
        (-50.0, 900.0),
        7.0,
        [0.10, 0.24, 0.05],
    )]);
    renderer.set_canopy_medium(CanopyMediumSettings {
        enabled: true,
        levels: 2,
    });
    let mut on = off;
    for _ in 0..=CANOPY_REBUILD_FRAMES {
        on = renderer.render_offscreen(&device, &frame).expect("on");
    }
    let on_near = region_mean_luma(&on.pixels, on.width, 96, 134, 160, 140);
    let on_far = region_mean_luma(&on.pixels, on.width, 96, 118, 160, 124);
    let step = (on_far - on_near).abs() / on_near.max(on_far).max(1e-6);
    eprintln!(
        "cascade_end_no_seam_at_30deg_sun: off=(near={off_near:.4}, far={off_far:.4}), \
         on=(near={on_near:.4}, far={on_far:.4}), step={:.2}%",
        step * 100.0
    );
    assert!(
        off_far > off_near * 1.5,
        "baseline without canopy medium should show the cascade-end jump (near={off_near:.4}, far={off_far:.4})"
    );
    assert!(
        step <= 0.10,
        "canopy medium cascade-end step must be <= 10%, got {:.2}% (near={on_near:.4}, far={on_far:.4})",
        step * 100.0
    );
}

/// Under low sun, both a horizontal scanline and a vertical scanline crossing the level-1
/// outer rim (614..960 m) must transition smoothly with no hard luminance step (ADR-16526).
#[test]
fn rim_scanline_has_no_hard_step_under_low_sun() {
    let Ok(device) = RenderDevice::shared_headless() else {
        eprintln!("skipping rim_scanline_has_no_hard_step_under_low_sun: no GPU adapter");
        return;
    };
    let map = flat_terrain(4096.0);
    // Wide uniform canopy covering [-1600, 1600] x [4, 24] x [-400, 1800] (16 m coarse voxels
    // matching level 1, LAI 3.8) so the level-1 rim sits squarely inside the forest.
    let mut splats = Vec::new();
    let cell = 16.0f32;
    let rho = 3.8 / cell;
    for iz in -25..115 {
        let z = (iz as f32 + 0.5) * cell;
        for ix in -100..100 {
            let x = (ix as f32 + 0.5) * cell;
            splats.push(CanopySplatVoxel::from_density(
                [x, 12.0, z],
                cell,
                [0.10, 0.23, 0.05],
                rho,
            ));
        }
    }
    let proxy = CanopyProxyInstance::from_splats(splats);

    // Camera at (0, 160, 0) looking at (0, 0, 820) with a wide horizontal FOV (aspect 2:1,
    // fov_y = 50 deg -> fov_x ~ 86 deg): along a horizontal scanline near the middle of the
    // frame (z ~ 800 m at center), radial distance r_eye sweeps from ~800 m at center out past
    // 1050 m at the left/right edges (crossing the 960 m outer rim horizontally), while the
    // center vertical column sweeps from ~350 m up past 1250 m (crossing the rim vertically).
    // Comparing ON/OFF attenuation ratio cancels out TerrainSharedDraw's procedural micro-noise
    // so any step comes purely from the canopy clipmap rim.
    let low_sun = [0.88, -0.26, -0.40];
    let mut scene = make_scene(960, 480, [0.0, 160.0, 0.0], [0.0, 0.0, 820.0], low_sun);
    scene.fov_y = 50f32.to_radians();
    scene.directional = DirectionalLightUniform::new(low_sun, [1.0, 0.80, 0.62], 35_000.0);

    let quality = desktop_high_quality();
    let frame = scene.as_frame_scene_with_quality(quality);

    let mut renderer = FrameRenderer::new();
    renderer.set_sun_shadow_range(Some(300.0));
    let draw =
        TerrainSharedDraw::new(&device, map, &floor_layers(), CdlodConfig::default(), 5).expect("terrain");
    renderer.set_shared_draw(Some(Box::new(draw) as Box<dyn SharedPassDraw + Send + Sync>));
    renderer.set_canopy_proxies(vec![proxy]);
    renderer.set_canopy_medium(CanopyMediumSettings {
        enabled: false,
        levels: 2,
    });
    let off = renderer.render_offscreen(&device, &frame).expect("rim off");

    renderer.set_canopy_medium(CanopyMediumSettings {
        enabled: true,
        levels: 2,
    });
    let mut out = off.clone();
    for _ in 0..=CANOPY_REBUILD_FRAMES {
        out = renderer.render_offscreen(&device, &frame).expect("rim settle");
    }

    let pixel_luma = |buf: &[u8], x: u32, y: u32| {
        let i = ((y * out.width + x) * 4) as usize;
        srgb_luma(&buf[i..i + 4])
    };

    // 1) Horizontal scanline at y = 252 (center z ~ 760 m inside fade band, edges r_eye > 1020 m):
    // average a 5-row band (y = 250..=254) to suppress 8-bit quantization jitter.
    let mut horiz = Vec::with_capacity(out.width as usize);
    for x in 0..out.width {
        let mut on_s = 0.0f32;
        let mut off_s = 0.0f32;
        for y in 250..=254 {
            on_s += pixel_luma(&out.pixels, x, y);
            off_s += pixel_luma(&off.pixels, x, y);
        }
        horiz.push(on_s / off_s.max(1e-5));
    }
    let h_center = horiz[(out.width / 2) as usize];
    let h_edge = 0.5 * (horiz[8] + horiz[(out.width - 9) as usize]);
    let h_contrast = (h_edge - h_center).abs();
    let h_max_step = horiz
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0f32, f32::max);

    // 2) Vertical scanline along x = 476..=484 from y = 198 (beyond rim, z > 1200 m) down to
    // y = 444 (well inside forest, z ~ 340 m).
    let mut vert = Vec::new();
    for y in 198..=444 {
        let mut on_s = 0.0f32;
        let mut off_s = 0.0f32;
        for x in 476..=484 {
            on_s += pixel_luma(&out.pixels, x, y);
            off_s += pixel_luma(&off.pixels, x, y);
        }
        vert.push(on_s / off_s.max(1e-5));
    }
    let v_far = vert.first().copied().unwrap_or(1.0);
    let v_near = vert.last().copied().unwrap_or(0.0);
    let v_contrast = (v_far - v_near).abs();
    let v_max_step = vert
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0f32, f32::max);

    let h_rel_step = h_max_step / h_contrast.max(1e-5);
    let v_rel_step = v_max_step / v_contrast.max(1e-5);
    eprintln!(
        "rim_scanline_low_sun: horiz(center={h_center:.4}, edge={h_edge:.4}, max_step={h_max_step:.5}, rel={:.2}%), \
         vert(near={v_near:.4}, far={v_far:.4}, max_step={v_max_step:.5}, rel={:.2}%)",
        h_rel_step * 100.0,
        v_rel_step * 100.0
    );
    assert!(
        v_near < v_far * 0.55,
        "forest inside rim must be darkened relative to neutral beyond rim (near={v_near:.4}, far={v_far:.4})"
    );
    assert!(
        h_center < h_edge * 0.90,
        "horizontal scanline center must be inside the fade band relative to neutral edges (center={h_center:.4}, edge={h_edge:.4})"
    );
    assert!(
        h_rel_step <= 0.04,
        "horizontal scanline through rim has a visible step: {:.2}% of contrast (max_step={h_max_step:.5})",
        h_rel_step * 100.0
    );
    assert!(
        v_rel_step <= 0.07,
        "vertical scanline through rim has a visible step: {:.2}% of contrast (max_step={v_max_step:.5})",
        v_rel_step * 100.0
    );
}
