// SPDX-License-Identifier: MPL-2.0
//! Lavapipe GPU tests for underwater per-channel Beer–Lambert fog and airless geometry-only fog
//! (ADR-14253).

use regia_render::shading_model::MaterialShading;
use regia_render::{
    ALPHA_ADDITIVE, ALPHA_BLEND, AtmosphereParameters, DirectionalLightUniform, FogMode, FogSettings,
    FrameQuality, FrameRenderer, LabMaterial, LabMesh, LabScene, LabVertex, OutdoorParams, PostSettings,
    RenderDevice, SkyBody, UnderwaterFog,
};

const SIZE: u32 = 64;

/// Serialises lavapipe device creation and teardown across this binary's test threads.
static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn device() -> (std::sync::MutexGuard<'static, ()>, RenderDevice) {
    let guard = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    (
        guard,
        RenderDevice::shared_headless().expect("headless device (lavapipe)"),
    )
}

fn vertical_quad(z: f32, half_extent: f32, y_center: f32, material: usize) -> LabMesh {
    let y0 = y_center - half_extent;
    let y1 = y_center + half_extent;
    let x0 = -half_extent;
    let x1 = half_extent;
    LabMesh {
        vertices: [
            ([x0, y0, z], [0.0, 1.0]),
            ([x1, y0, z], [1.0, 1.0]),
            ([x1, y1, z], [1.0, 0.0]),
            ([x0, y1, z], [0.0, 0.0]),
        ]
        .map(|(p, uv)| LabVertex::from_pos_normal_uv(p, [0.0, 0.0, 1.0], uv))
        .to_vec(),
        indices: vec![0, 1, 2, 0, 2, 3],
        material,
        ..LabMesh::unskinned()
    }
}

fn horizontal_quad(y: f32, half_x: f32, z_near: f32, z_far: f32, material: usize) -> LabMesh {
    LabMesh {
        vertices: [
            ([-half_x, y, z_near], [0.0, 0.0]),
            ([half_x, y, z_near], [1.0, 0.0]),
            ([half_x, y, z_far], [1.0, 1.0]),
            ([-half_x, y, z_far], [0.0, 1.0]),
        ]
        .map(|(p, uv)| LabVertex::from_pos_normal_uv(p, [0.0, 1.0, 0.0], uv))
        .to_vec(),
        indices: vec![0, 2, 1, 0, 3, 2],
        material,
        ..LabMesh::unskinned()
    }
}

fn pixel(pixels: &[u8], w: u32, x: u32, y: u32) -> [u8; 4] {
    let i = ((y * w + x) * 4) as usize;
    [pixels[i], pixels[i + 1], pixels[i + 2], pixels[i + 3]]
}

fn center(pixels: &[u8]) -> [u8; 4] {
    pixel(pixels, SIZE, SIZE / 2, SIZE / 2)
}

/// An underwater blended quad does not write depth, so the opaque depth buffer behind it holds
/// the background wall's distance. Because underwater Beer–Lambert attenuation runs per fragment
/// in the forward pass, the blended quad is fogged by its own distance rather than the wall
/// depth behind it, and red attenuates faster than blue per channel.
#[test]
fn underwater_blended_quad_is_fogged_by_own_distance_not_background_depth() {
    let (_gpu, device) = device();
    let water = FogSettings::underwater([0.60, 0.12, 0.03], [0.0, 0.12, 0.25]);

    let render_blended = |quad_z: f32, wall_z: f32, fog: FogSettings| {
        let lab = LabScene {
            width: SIZE,
            height: SIZE,
            eye: [0.0, 0.0, 0.0],
            target: [0.0, 0.0, -10.0],
            fov_y: 0.8,
            near: 0.1,
            far: 120.0,
            depth_prepass: true,
            directional_shadows: false,
            ibl: false,
            exposure_ev: 0.0,
            ambient_lux: 0.0,
            double_sided: true,
            post: None,
            directional: DirectionalLightUniform::new([0.0, -1.0, 0.0], [1.0; 3], 0.0),
            local_lights: vec![],
            materials: vec![
                // 0: opaque dark background wall at `wall_z`
                LabMaterial {
                    base_color: [0.0, 0.0, 0.0, 1.0],
                    roughness: 1.0,
                    ..LabMaterial::default()
                },
                // 1: alpha-blended white emitter (writes no depth; alpha = 1.0 isolates its own color)
                LabMaterial {
                    base_color: [1.0, 1.0, 1.0, 1.0],
                    emissive: [1.0, 1.0, 1.0],
                    emissive_intensity: 1.0,
                    alpha_mode: ALPHA_BLEND,
                    ..LabMaterial::default()
                },
            ],
            meshes: vec![
                vertical_quad(wall_z, 80.0, 0.0, 0),
                vertical_quad(quad_z, 12.0, 0.0, 1),
            ],
        };
        let mut renderer = FrameRenderer::new();
        renderer.set_material_shading([(1, MaterialShading::emissive())]);
        let mut frame = lab.as_frame_scene_with_quality(FrameQuality::LAB);
        frame.fog = fog;
        let out = renderer.render_offscreen(&device, &frame).expect("frame").pixels;
        center(&out)
    };

    let clear = render_blended(-2.0, -20.0, FogSettings::default());
    assert!(
        clear[0] > 180 && clear[0].abs_diff(clear[2]) <= 2,
        "unfogged white blended quad should be neutral white: {clear:?}"
    );

    // Same blended quad at d = 2 m in front of an opaque wall at 20 m vs 80 m.
    // A depth-buffer post-pass would see 20 m vs 80 m (and wipe out red completely at 20 m:
    // exp(-0.6 * 20) = 6e-6). Per-fragment fog uses the quad's own 2 m distance in both cases.
    let near_over_20m = render_blended(-2.0, -20.0, water);
    let near_over_80m = render_blended(-2.0, -80.0, water);
    assert_eq!(
        near_over_20m, near_over_80m,
        "blended quad must be fogged by its own distance, not the background wall depth"
    );
    assert!(
        near_over_20m[2] > near_over_20m[1] && near_over_20m[1] > near_over_20m[0],
        "per-channel Beer-Lambert: blue > green > red underwater: {near_over_20m:?}"
    );
    assert!(
        near_over_20m[0] > 80,
        "at 2 m, exp(-1.2) ~ 0.30 keeps visible red (not extinguished by the 20 m wall): {near_over_20m:?}"
    );

    // Moving the blended quad itself to d = 12 m attenuates red strongly while blue persists.
    let far_over_80m = render_blended(-12.0, -80.0, water);
    assert!(
        far_over_80m[0] + 60 < near_over_80m[0],
        "farther blended quad loses red along its own 12 m water column: near={near_over_80m:?}, far={far_over_80m:?}"
    );
    assert!(
        far_over_80m[2] > far_over_80m[0] + 80,
        "farther blended quad remains strongly blue-cyan: {far_over_80m:?}"
    );

    // Zero red extinction with non-zero green/blue extinction must still apply (params.x == 0).
    let zero_red_water = FogSettings::underwater([0.0, 0.8, 0.8], [0.0, 0.0, 0.0]);
    let zero_red_px = render_blended(-4.0, -20.0, zero_red_water);
    assert!(
        zero_red_px[0] > 180 && zero_red_px[1] < 80 && zero_red_px[2] < 80,
        "zero red extinction preserves red while attenuating green and blue: {zero_red_px:?}"
    );
}

/// An underwater additive draw attenuates per channel by Beer–Lambert transmittance without
/// injecting water in-scatter (the destination already carries the water column's in-scatter).
#[test]
fn underwater_additive_draw_attenuates_per_channel_without_inscatter() {
    let (_gpu, device) = device();
    let water = FogSettings::underwater([0.8, 0.05, 0.02], [0.0, 0.5, 0.9]);
    let render_with = |add_black: bool, add_white: bool| {
        let mut materials = vec![];
        let mut meshes = vec![];
        if add_black {
            materials.push(LabMaterial {
                alpha_mode: ALPHA_ADDITIVE,
                base_color: [0.0; 4],
                ..LabMaterial::default()
            });
            meshes.push(vertical_quad(-4.0, 12.0, 0.0, materials.len() - 1));
        }
        if add_white {
            materials.push(LabMaterial {
                alpha_mode: ALPHA_ADDITIVE,
                base_color: [1.0; 4],
                emissive: [1.0, 1.0, 1.0],
                emissive_intensity: 1.0,
                ..LabMaterial::default()
            });
            meshes.push(vertical_quad(-4.0, 12.0, 0.0, materials.len() - 1));
        }
        let lab = LabScene {
            width: SIZE,
            height: SIZE,
            eye: [0.0, 0.0, 0.0],
            target: [0.0, 0.0, -10.0],
            fov_y: 0.8,
            near: 0.1,
            far: 50.0,
            depth_prepass: false,
            directional_shadows: false,
            ibl: false,
            exposure_ev: 0.0,
            ambient_lux: 0.0,
            double_sided: true,
            post: None,
            directional: DirectionalLightUniform::new([0.0, -1.0, 0.0], [0.0; 3], 0.0),
            local_lights: vec![],
            materials,
            meshes,
        };
        let mut renderer = FrameRenderer::new();
        let mut frame = lab.as_frame_scene_with_quality(FrameQuality::LAB);
        frame.fog = water;
        center(&renderer.render_offscreen(&device, &frame).expect("frame").pixels)
    };
    let empty = render_with(false, false);
    let black_add = render_with(true, false);
    assert_eq!(
        black_add, empty,
        "black additive quad underwater must add zero in-scatter"
    );
    let white_add = render_with(false, true);
    assert!(
        white_add[2] > white_add[0] + 60,
        "white additive quad at 4 m attenuates red strongly while blue transmits: {white_add:?}"
    );
}

/// With `airless: true`, sky pixels above the horizon stay bit-identical to fog-off on both the
/// physical airless LUT sky (`fs_sky_hdr`, showing black space, stars and a lit planet) and the
/// procedural sky (`fs_sky`), while geometry below the horizon is fogged.
#[test]
fn airless_fog_leaves_sky_above_horizon_unchanged_and_fogs_geometry() {
    let (_gpu, device) = device();
    let fog_orange = [0.85, 0.25, 0.05];

    // 1. Physical airless LUT sky (`fs_sky_hdr`) with black space, stars and a lit planet above
    // the horizon, plus a green ground plane below the horizon.
    let post = PostSettings {
        auto_exposure: false,
        exposure_ev: 8.0,
        bloom: false,
        taa: false,
        ..PostSettings::golden_deterministic()
    };
    let outdoor = OutdoorParams {
        planet: AtmosphereParameters::airless(),
        sky_body: Some(SkyBody {
            direction: [0.0, 0.30, -1.0],
            angular_diameter_deg: 18.0,
            tint: [0.9, 0.85, 0.75],
            bands: 0.4,
            fill_lux: None,
        }),
        ..OutdoorParams::default()
    };
    let ground_material = LabMaterial {
        base_color: [0.05, 0.8, 0.1, 1.0],
        emissive: [0.05, 0.8, 0.1],
        emissive_intensity: 300.0,
        roughness: 1.0,
        ..LabMaterial::default()
    };
    let lab_lut = LabScene {
        width: SIZE,
        height: SIZE,
        eye: [0.0, 2.0, 0.0],
        target: [0.0, 2.0, -10.0],
        fov_y: 0.9,
        near: 0.1,
        far: 100.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: true,
        exposure_ev: 8.0,
        ambient_lux: 0.0,
        double_sided: true,
        post: Some(post.clone()),
        // Shine from behind the camera onto the planet in front (-Z) so its lit hemisphere faces us.
        directional: DirectionalLightUniform::new([0.2, -0.3, -0.9], [1.0; 3], 40_000.0),
        local_lights: vec![],
        materials: vec![ground_material.clone()],
        meshes: vec![horizontal_quad(0.0, 50.0, -1.0, -40.0, 0)],
    };
    let render_lut = |fog: FogSettings| {
        let mut r = FrameRenderer::new();
        r.set_outdoor(outdoor.clone());
        r.set_material_shading([(0, MaterialShading::emissive())]);
        let mut frame = lab_lut.as_frame_scene_with_quality(FrameQuality::LAB);
        frame.post = Some(&post);
        frame.fog = fog;
        r.render_offscreen(&device, &frame).expect("frame").pixels
    };

    let clear = render_lut(FogSettings::default());
    let fogged_sky = render_lut(FogSettings::linear(2.0, 10.0, fog_orange));
    let airless_lin = render_lut(FogSettings::linear_airless(2.0, 10.0, fog_orange));
    let airless_exp = render_lut(FogSettings {
        enabled: true,
        mode: FogMode::Exponential,
        density: 0.25,
        height_falloff: 0.0,
        base_height: 0.0,
        color: fog_orange,
        sky_inscatter: false,
        underwater: UnderwaterFog::OFF,
        airless: true,
    });

    // Upper rows (y in 0..24) are strictly above the horizon (black space, stars, and lit planet).
    // Non-airless linear fog overwrites them with orange; airless linear and exponential leave
    // every single sky pixel bit-identical to fog-off.
    let space_px = pixel(&clear, SIZE, 4, 4);
    let planet_px = pixel(&clear, SIZE, SIZE / 2, 12);
    assert!(
        space_px[0] < 10 && space_px[1] < 10 && space_px[2] < 10,
        "airless space background should be black: {space_px:?}"
    );
    assert!(
        planet_px[0] > 40,
        "lit planet body should be visible above the horizon: {planet_px:?}"
    );
    let control_space = pixel(&fogged_sky, SIZE, 4, 4);
    assert!(
        control_space[0] > 100 && control_space[0] > control_space[2] + 40,
        "control (airless=false) must fog the sky: {control_space:?}"
    );
    let top_bytes = (24 * SIZE * 4) as usize;
    assert_eq!(
        &airless_lin[..top_bytes],
        &clear[..top_bytes],
        "airless linear fog must leave every sky pixel above the horizon bit-identical"
    );
    assert_eq!(
        &airless_exp[..top_bytes],
        &clear[..top_bytes],
        "airless exponential fog must leave every sky pixel above the horizon bit-identical"
    );

    // Lower row (y = 52) hits the green ground plane ~8 m away: airless must fog it toward orange.
    let ground_clear = pixel(&clear, SIZE, SIZE / 2, 52);
    let ground_ctrl = pixel(&fogged_sky, SIZE, SIZE / 2, 52);
    let ground_airless = pixel(&airless_lin, SIZE, SIZE / 2, 52);
    let ground_exp = pixel(&airless_exp, SIZE, SIZE / 2, 52);
    assert!(
        ground_clear[1] > ground_clear[0] + 40,
        "clear ground is green: {ground_clear:?}"
    );
    assert_eq!(
        ground_airless, ground_ctrl,
        "airless linear fog must fog geometry identically to non-airless linear fog"
    );
    assert!(
        ground_airless[0] > ground_clear[0] + 40,
        "airless linear fog must shift ground toward orange fog colour: clear={ground_clear:?}, airless={ground_airless:?}"
    );
    assert!(
        ground_exp[0] > ground_clear[0] + 40,
        "airless exponential fog must shift ground toward orange fog colour: clear={ground_clear:?}, exp={ground_exp:?}"
    );

    // 2. Analytic procedural sky (`fs_sky`, no post stack): same invariant.
    let lab_proc = LabScene {
        post: None,
        exposure_ev: 0.0,
        materials: vec![LabMaterial {
            base_color: [0.05, 0.8, 0.1, 1.0],
            emissive: [0.05, 0.8, 0.1],
            emissive_intensity: 1.0,
            roughness: 1.0,
            ..LabMaterial::default()
        }],
        ..lab_lut
    };
    let render_proc = |fog: FogSettings| {
        let mut r = FrameRenderer::new();
        r.set_material_shading([(0, MaterialShading::emissive())]);
        let mut frame = lab_proc.as_frame_scene_with_quality(FrameQuality::LAB);
        frame.fog = fog;
        r.render_offscreen(&device, &frame).expect("frame").pixels
    };
    let proc_clear = render_proc(FogSettings::default());
    let proc_ctrl = render_proc(FogSettings::linear(2.0, 10.0, fog_orange));
    let proc_airless = render_proc(FogSettings::linear_airless(2.0, 10.0, fog_orange));
    assert_ne!(
        &proc_ctrl[..top_bytes],
        &proc_clear[..top_bytes],
        "control (airless=false) must fog the procedural sky"
    );
    assert_eq!(
        &proc_airless[..top_bytes],
        &proc_clear[..top_bytes],
        "airless linear fog must leave procedural sky pixels above the horizon bit-identical"
    );
    assert_eq!(
        pixel(&proc_airless, SIZE, SIZE / 2, 52),
        pixel(&proc_ctrl, SIZE, SIZE / 2, 52),
        "procedural-sky path: airless linear fog still fogs ground geometry"
    );
}

/// Default settings (`underwater.enabled = false`, `airless = false`) produce the exact legacy
/// uniform encodings and bit-identical lavapipe output across repeated draws.
#[test]
fn defaults_preserve_legacy_packing_and_bit_identical_renders() {
    let (_gpu, device) = device();
    assert_eq!(FogSettings::default().params_vec4(), [0.012, 0.08, 0.0, 0.0]);
    assert_eq!(FogSettings::outdoor_haze().params_vec4(), [0.018, 0.06, 0.0, 1.0]);
    assert_eq!(
        FogSettings::linear(50.0, 175.0, [0.2, 0.3, 0.4]).params_vec4(),
        [1.0 / 125.0, 50.0, 0.0, regia_render::GPU_FOG_LINEAR_FLAG]
    );

    let lab = LabScene {
        width: SIZE,
        height: SIZE,
        eye: [0.0, 2.0, 4.0],
        target: [0.0, 0.0, -4.0],
        fov_y: 0.9,
        near: 0.1,
        far: 60.0,
        depth_prepass: false,
        directional_shadows: false,
        ibl: true,
        exposure_ev: 0.0,
        ambient_lux: 0.2,
        double_sided: true,
        post: None,
        directional: DirectionalLightUniform::new([0.2, -0.8, -0.5], [1.0; 3], 2.0),
        local_lights: vec![],
        materials: vec![LabMaterial {
            base_color: [0.3, 0.6, 0.2, 1.0],
            roughness: 0.9,
            ..LabMaterial::default()
        }],
        meshes: vec![horizontal_quad(0.0, 20.0, 4.0, -30.0, 0)],
    };
    for fog in [
        FogSettings::default(),
        FogSettings::outdoor_haze(),
        FogSettings::aerial(),
        FogSettings::linear(2.0, 15.0, [0.5, 0.6, 0.7]),
    ] {
        let run = || {
            let mut r = FrameRenderer::new();
            let mut frame = lab.as_frame_scene_with_quality(FrameQuality::LAB);
            frame.fog = fog;
            r.render_offscreen(&device, &frame).expect("frame").pixels
        };
        assert_eq!(run(), run(), "deterministic bit-identical frame for {fog:?}");
    }
}
