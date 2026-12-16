// SPDX-License-Identifier: MPL-2.0
//! The terrain's underside (`TerrainSharedDraw::set_underside`): a camera below the heightfield,
//! looking up beside a hole, sees the ground's underside, lit by a lamp below it, where it saw
//! the sky before (the shared passes cull back faces, and from below every terrain triangle is
//! one). The hole itself stays open. Without the switch the camera passes draw nothing more
//! (no underside draw is counted).
//!
//! The world is airless and the sun is off, so the sky is black and the lamp below the ground
//! is the only light: a pixel that reads the ground's warm albedo is the underside.

use std::sync::OnceLock;

use regia_render::{
    AtmosphereParameters, AtmospherePreset, DirectionalLightUniform, FrameQuality, FrameRenderer,
    LabLocalLight, LabPointLight, LabScene, OutdoorParams, PostSettings, RenderDevice, RenderProfile,
    RenderProfilePreset, SharedPassDraw, SkyBody,
};
use regia_terrain::{
    CdlodConfig, HoleShape, HolesMask, LayerDesc, LayerTextures, MaterialParams, Rgba8Image,
    TerrainDrawStats, TerrainLayers, TerrainMap, TerrainMaterial, TerrainRelief, TerrainSharedDraw,
};

const W: u32 = 192;
const H: u32 = 108;
const EV: f32 = 8.0;
/// Below the ground, looking up past the hole.
const EYE: [f32; 3] = [0.0, -6.0, -10.0];
const TARGET: [f32; 3] = [0.0, 0.0, 2.0];
/// The ground's albedo (linear): warm, so the underside reads as the ground, not a grey sky.
const ALBEDO: [f32; 3] = [0.6, 0.3, 0.12];

fn device() -> &'static RenderDevice {
    static DEVICE: OnceLock<RenderDevice> = OnceLock::new();
    DEVICE.get_or_init(|| match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU device (lavapipe?): {err}"),
    })
}

/// A square hole 6 m across at the origin.
fn hole() -> HolesMask {
    HolesMask::from_shapes(vec![HoleShape::Rect {
        center: [0.0, 0.0],
        half_extents: [3.0, 3.0],
        rotation_radians: 0.0,
    }])
    .expect("hole")
}

/// The cells whose underside draws: 28 m across, around the hole.
fn roof() -> HolesMask {
    HolesMask::from_shapes(vec![HoleShape::Rect {
        center: [0.0, 0.0],
        half_extents: [14.0, 14.0],
        rotation_radians: 0.0,
    }])
    .expect("roof")
}

/// Flat ground at y = 0, 64 m across (65² samples), in [`ALBEDO`], with [`hole`] cut.
fn ground() -> TerrainSharedDraw {
    let map = TerrainMap::from_heights(65, 65, vec![0.0; 65 * 65], 64.0, 80.0, -40.0).expect("plane");
    let stack = TerrainLayers {
        layers: vec![LayerDesc {
            name: "ground".into(),
            albedo: [1.0, 1.0, 1.0],
            roughness: 1.0,
            tiling: 1.0,
            slope_min: 0.0,
            slope_max: 1.6,
            altitude_min: -100.0,
            altitude_max: 100.0,
            blend_sharpness: 0.15,
            triplanar: false,
            ..LayerDesc::ground()
        }],
        ..Default::default()
    };
    let [r, g, b] = ALBEDO.map(regia_terrain::linear_to_srgb8);
    let mut draw = TerrainSharedDraw::new(device(), map, &stack, CdlodConfig::default(), 3).expect("terrain");
    draw.set_material(
        &TerrainMaterial {
            layers: vec![Some(LayerTextures {
                albedo: Rgba8Image::solid(64, 64, [r, g, b, 255]),
                normal: Rgba8Image::neutral_normal(64),
                height: Rgba8Image::neutral_height(64),
                orm: Rgba8Image::solid(64, 64, [255, 255, 0, 255]),
                use_orm: false,
            })],
            macro_set: None,
            params: MaterialParams::default(),
        },
        &[],
    )
    .expect("material");
    draw.set_relief(TerrainRelief::off());
    draw.set_holes(Some(&hole()));
    draw
}

/// A lamp 2 m below the hole: 5000 lux straight above it.
fn lamp() -> LabLocalLight {
    let d = 2.0f32;
    LabLocalLight::Point(LabPointLight {
        position: [0.0, -d, 0.0],
        color: [1.0, 1.0, 1.0],
        intensity: 4.0 * std::f32::consts::PI * 5000.0 * d * d,
        radius: 30.0,
        cast_shadows: false,
        source_radius: None,
    })
}

/// One frame of `draw` from below, lit by [`lamp`] only; the pixels and the draw's counters.
fn frame(draw: TerrainSharedDraw) -> (Vec<u8>, std::sync::Arc<TerrainDrawStats>) {
    let stats = draw.stats();
    let post = PostSettings {
        exposure_ev: EV,
        ..PostSettings::golden_deterministic()
    };
    let scene = LabScene {
        width: W,
        height: H,
        eye: EYE,
        target: TARGET,
        fov_y: 0.9,
        near: 0.1,
        far: 2000.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: true,
        exposure_ev: EV,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(post.clone()),
        directional: DirectionalLightUniform::new([-0.5, -0.6, 0.3], [1.0, 1.0, 1.0], 0.0),
        local_lights: vec![lamp()],
        materials: vec![regia_render::LabMaterial::default()],
        meshes: Vec::new(),
    };
    let mut quality =
        FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::DesktopHigh));
    quality.taau = false;
    quality.gi_probes = false;
    let mut frame = scene.as_frame_scene_with_quality(quality);
    frame.post = Some(&post);
    let mut renderer = FrameRenderer::new();
    renderer.set_outdoor(OutdoorParams {
        planet: AtmosphereParameters::from_preset(AtmospherePreset::Airless),
        ..OutdoorParams::default()
    });
    renderer.set_shared_draw(Some(Box::new(draw) as Box<dyn SharedPassDraw + Send + Sync>));
    let px = renderer.render_offscreen(device(), &frame).expect("frame").pixels;
    if let Some(dir) = regia_core::brand::env_var_os("TERRAIN_UNDERSIDE_DUMP") {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::path::Path::new(&dir).join(format!("terrain_underside_{n:02}.png"));
        if let Ok(file) = std::fs::File::create(&path) {
            let mut encoder = png::Encoder::new(file, W, H);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            if let Ok(mut writer) = encoder.write_header() {
                let _ = writer.write_image_data(&px);
            }
        }
    }
    (px, stats)
}

fn srgb_to_linear(c: u8) -> f64 {
    let c = f64::from(c) / 255.0;
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// Mean display-linear red, green and blue over the `(2r+1)²` pixels around `(x, y)`.
fn patch(px: &[u8], (x, y): (u32, u32), r: u32) -> [f64; 3] {
    let mut sum = [0.0; 3];
    let mut n = 0.0;
    for yy in y - r..=y + r {
        for xx in x - r..=x + r {
            let i = ((yy * W + xx) * 4) as usize;
            for (c, s) in sum.iter_mut().enumerate() {
                *s += srgb_to_linear(px[i + c]);
            }
            n += 1.0;
        }
    }
    sum.map(|s| s / n)
}

fn luma(c: [f64; 3]) -> f64 {
    0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2]
}

/// The screen pixel of world point `p` (the frame's camera).
fn project(p: [f32; 3]) -> (u32, u32) {
    use regia_core::glam::camera::rh::{proj::directx::perspective, view::look_at_mat4};
    use regia_core::glam::{Vec3, Vec4};
    let view = look_at_mat4(Vec3::from(EYE), Vec3::from(TARGET), Vec3::Y);
    let proj = perspective(0.9, W as f32 / H as f32, 0.1, 2000.0);
    let clip = proj * view * Vec4::new(p[0], p[1], p[2], 1.0);
    let ndc = clip / clip.w;
    (
        ((ndc.x * 0.5 + 0.5) * W as f32) as u32,
        ((0.5 - ndc.y * 0.5) * H as f32) as u32,
    )
}

/// Ground beside the hole (2 m past its edge) and the hole's center, on screen.
fn probes() -> ((u32, u32), (u32, u32)) {
    (project([5.0, 0.0, 0.0]), project([0.0, 0.0, 0.0]))
}

#[test]
fn a_camera_below_sees_the_underside_beside_a_hole() {
    let (beside, center) = probes();
    let (plain, plain_stats) = frame(ground());
    let mut roofed = ground();
    roofed.set_underside(Some(&roof()));
    assert_eq!(roofed.underside(), Some(&roof()));
    let (under, under_stats) = frame(roofed);
    let (sky, ground_px) = (patch(&plain, beside, 2), patch(&under, beside, 2));
    let (hole_plain, hole_under) = (patch(&plain, center, 2), patch(&under, center, 2));
    eprintln!(
        "beside the hole: {sky:.4?} -> {ground_px:.4?}; in the hole: {hole_plain:.4?} -> {hole_under:.4?}; \
         underside nodes {}, draws {}",
        under_stats.underside_nodes(),
        under_stats.underside_draws()
    );
    // Without the switch the ground beside the hole is culled: the camera sees the black sky.
    assert!(
        luma(sky) < 0.005,
        "the ground beside the hole drew from below without the switch: {sky:?}"
    );
    // With it, the underside: the lamp lights it in the ground's warm albedo.
    assert!(
        luma(ground_px) > 0.02,
        "the underside beside the hole is not drawn (or not lit by the lamp below it): {ground_px:?}"
    );
    assert!(
        ground_px[0] > 2.0 * ground_px[2],
        "the underside does not read as the ground's albedo {ALBEDO:?}: {ground_px:?}"
    );
    // The hole stays open: the sky through it.
    assert!(
        luma(hole_under) < 0.005,
        "the underside drew over the hole: {hole_under:?} (without it {hole_plain:?})"
    );
    assert!(under_stats.underside_draws() > 0 && under_stats.underside_nodes() > 0);
    // Without the switch the passes draw nothing more.
    assert_eq!(plain_stats.underside_draws(), 0);
    assert_eq!(plain_stats.underside_nodes(), 0);
}

#[test]
fn the_underside_is_lit_only_from_below() {
    // A strong sun from above and a sky: the underside stays dark without a lamp under it.
    let (beside, _) = probes();
    let mut roofed = ground();
    roofed.set_underside(Some(&roof()));
    let stats = roofed.stats();
    let post = PostSettings {
        exposure_ev: EV,
        ..PostSettings::golden_deterministic()
    };
    let scene = LabScene {
        width: W,
        height: H,
        eye: EYE,
        target: TARGET,
        fov_y: 0.9,
        near: 0.1,
        far: 2000.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: true,
        exposure_ev: EV,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(post.clone()),
        directional: DirectionalLightUniform::new([-0.3, -0.9, 0.2], [1.0, 1.0, 1.0], 5000.0),
        local_lights: Vec::new(),
        materials: vec![regia_render::LabMaterial::default()],
        meshes: Vec::new(),
    };
    let mut quality =
        FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::DesktopHigh));
    quality.taau = false;
    quality.gi_probes = false;
    let mut frame = scene.as_frame_scene_with_quality(quality);
    frame.post = Some(&post);
    let mut renderer = FrameRenderer::new();
    renderer.set_outdoor(OutdoorParams {
        planet: AtmosphereParameters::from_preset(AtmospherePreset::Airless),
        ..OutdoorParams::default()
    });
    renderer.set_shared_draw(Some(Box::new(roofed) as Box<dyn SharedPassDraw + Send + Sync>));
    let px = renderer.render_offscreen(device(), &frame).expect("frame").pixels;
    let under = patch(&px, beside, 2);
    eprintln!("underside under a 5000 lux sun: {under:.4?}");
    assert!(stats.underside_draws() > 0, "the underside did not draw");
    assert!(
        luma(under) < 0.005,
        "the sun from above lit the underside: {under:?}"
    );
}

#[test]
fn the_sky_bodys_fill_does_not_reach_the_underside() {
    // A sky body grazing the horizon: the underside's reversed normal faces it (as a sloped roof's
    // does a low body), and the horizon march only fades the fill past the horizon. No lamp and no
    // sun, so any light on the underside is the planet-shine fill.
    let (beside, _) = probes();
    let mut roofed = ground();
    roofed.set_underside(Some(&roof()));
    let stats = roofed.stats();
    let post = PostSettings {
        exposure_ev: EV,
        ..PostSettings::golden_deterministic()
    };
    let scene = LabScene {
        width: W,
        height: H,
        eye: EYE,
        target: TARGET,
        fov_y: 0.9,
        near: 0.1,
        far: 2000.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: true,
        exposure_ev: EV,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(post.clone()),
        directional: DirectionalLightUniform::new([-0.3, -0.9, 0.2], [1.0, 1.0, 1.0], 0.0),
        local_lights: Vec::new(),
        materials: vec![regia_render::LabMaterial::default()],
        meshes: Vec::new(),
    };
    let mut quality =
        FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::DesktopHigh));
    quality.taau = false;
    quality.gi_probes = false;
    let mut frame = scene.as_frame_scene_with_quality(quality);
    frame.post = Some(&post);
    let mut renderer = FrameRenderer::new();
    renderer.set_ddgi_enabled(Some(false));
    renderer.set_outdoor(OutdoorParams {
        planet: AtmosphereParameters::from_preset(AtmospherePreset::Airless),
        // Toward +X, 0.05 rad below the horizon: off screen, and facing the reversed normal.
        sky_body: Some(SkyBody {
            direction: [1.0, -0.05, 0.0],
            tint: [1.0, 1.0, 1.0],
            fill_lux: Some(200_000.0),
            ..SkyBody::jupiter_from_europa()
        }),
        ..OutdoorParams::default()
    });
    renderer.set_shared_draw(Some(Box::new(roofed) as Box<dyn SharedPassDraw + Send + Sync>));
    let px = renderer.render_offscreen(device(), &frame).expect("frame").pixels;
    let under = patch(&px, beside, 2);
    eprintln!("underside beside a grazing 200000 lux sky body: {under:.4?}");
    assert!(stats.underside_draws() > 0, "the underside did not draw");
    assert!(
        luma(under) < 0.005,
        "the sky body's fill lit the underside: {under:?}"
    );
}

#[test]
fn an_empty_or_cleared_mask_turns_the_underside_off() {
    let mut draw = ground();
    draw.set_underside(Some(&HolesMask::default()));
    assert_eq!(draw.underside(), None, "an empty mask draws no underside");
    draw.set_underside(Some(&roof()));
    assert!(draw.underside().is_some());
    draw.set_underside(None);
    assert_eq!(draw.underside(), None);
    let (_, stats) = frame(draw);
    assert_eq!(stats.underside_draws(), 0, "a cleared underside still drew");
}
