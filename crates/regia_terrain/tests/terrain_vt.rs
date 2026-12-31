// SPDX-License-Identifier: MPL-2.0
//! Terrain virtual texture (ADR-117 "Terrain virtual texture").
//!
//! - The bake rebuilds, for every texel, the surface point the colour pass would interpolate
//!   at that XZ: its height matches the CPU mirror of the drawn CDLOD surface
//!   ([`regia_terrain::RenderedSurface::heights`]) under a morphing LOD.
//! - Page borders are crack-free: a page's border texels are bit-identical to its
//!   neighbours' edge texels, in every map.
//! - A held camera converges: every requested page resident, nothing re-baked.
//! - The frame with the texture matches the frame without it.
//! - VT-served pixels get the uncached path's horizon visibility (the planet-shine fill
//!   hidden behind the hills; ADR-117 addendum v0.1.2), and map E holds the slopes.
//! - A host that re-sends a jittering sun and ambient every frame does not flush the cache;
//!   a real sun turn does.
//! - Quality parity (KI-WD-008, ADR-10227): under Desktop Low's 4x anisotropic filtering the
//!   cache's served pixels stay within `PARITY_ANISO_FLOOR_DB` of the per-pixel surface; the
//!   full PSNR / SSIM table per host is a hand-run measurement (`quality_parity_table`).

use std::sync::OnceLock;

use regia_render::{
    AtmosphereParameters, AtmospherePreset, DirectionalLightUniform, FrameQuality, FrameRenderer, LabScene,
    OutdoorParams, PostSettings, RenderDevice, RenderProfile, RenderProfilePreset, SharedPassDraw, SkyBody,
};
use regia_terrain::{
    CdlodConfig, LayerDesc, LayerTextures, MaterialParams, RenderedSurface, Rgba8Image, TerrainLayers,
    TerrainMap, TerrainMaterial, TerrainSharedDraw, TerrainVtHandle, VirtualTextureSettings, VtCache,
    VtDepthTest,
};

const W: u32 = 320;
const H: u32 = 180;
const EYE: [f32; 3] = [10.0, 15.0, -60.0];

fn device() -> &'static RenderDevice {
    static DEVICE: OnceLock<RenderDevice> = OnceLock::new();
    DEVICE.get_or_init(|| match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU device (lavapipe?): {err}"),
    })
}

/// 512 m, 1 m samples: rolling hills, so the CDLOD morph moves vertices everywhere, and a
/// cliff near the camera (cliff relief draws the fine grid there).
fn map() -> TerrainMap {
    let n = 513u32;
    let world = 512.0f32;
    let mut heights = Vec::with_capacity((n * n) as usize);
    for row in 0..n {
        for col in 0..n {
            let x = col as f32 / (n - 1) as f32 * world - world * 0.5;
            let z = row as f32 / (n - 1) as f32 * world - world * 0.5;
            // A 30 m cliff across the view (steep enough for cliff relief's fine grid).
            let t = ((x - 20.0) / 12.0).clamp(0.0, 1.0);
            let cliff = 30.0 * t * t * (3.0 - 2.0 * t);
            heights
                .push(8.0 * (x / 23.0).sin() * (z / 31.0).cos() + 3.0 * (x / 7.0 + z / 11.0).sin() + cliff);
        }
    }
    TerrainMap::from_heights(n, n, heights, world, 40.0, -20.0).expect("map")
}

fn settings() -> VirtualTextureSettings {
    VirtualTextureSettings {
        lod0_texel_m: 0.05,
        page_texels: 30,
        atlas_slots: 24,
        near_m: 0.0,
        bakes_per_frame: 600,
        rebakes_per_frame: 0,
        // These frames have no temporal filter.
        stochastic_lod: false,
        ..VirtualTextureSettings::default()
    }
}

fn draw(vt: Option<VirtualTextureSettings>, debug_view: u32) -> TerrainSharedDraw {
    draw_with_normals(vt, debug_view, false)
}

/// [`draw`] with the layer's normal map neutral or texel-scale noise (`detailed`).
fn draw_with_normals(
    vt: Option<VirtualTextureSettings>,
    debug_view: u32,
    detailed: bool,
) -> TerrainSharedDraw {
    let mut draw = draw_material(debug_view, detailed);
    draw.set_virtual_texture(vt).expect("virtual texture");
    draw
}

/// The draw before the host chooses anything about the virtual texture.
fn draw_without_host_choice(debug_view: u32) -> TerrainSharedDraw {
    draw_material(debug_view, false)
}

fn draw_material(debug_view: u32, detailed_normals: bool) -> TerrainSharedDraw {
    let stack = TerrainLayers {
        layers: vec![LayerDesc {
            name: "ground".into(),
            albedo: [1.0, 1.0, 1.0],
            roughness: 1.0,
            slope_min: 0.0,
            slope_max: 1.6,
            altitude_min: -100.0,
            altitude_max: 100.0,
            ..LayerDesc::ground()
        }],
        ..Default::default()
    };
    let v = regia_terrain::linear_to_srgb8(0.4);
    let mut draw =
        TerrainSharedDraw::new(device(), map(), &stack, CdlodConfig::default(), 3).expect("terrain");
    draw.set_material(
        &TerrainMaterial {
            layers: vec![Some(LayerTextures {
                albedo: noise_albedo(v),
                normal: if detailed_normals {
                    noise_normal()
                } else {
                    Rgba8Image::neutral_normal(64)
                },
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
    draw.set_debug_view(debug_view);
    draw
}

/// A 64² albedo with texel-scale value noise around `v` (texture detail for the frame
/// comparison to reconstruct).
fn noise_albedo(v: u8) -> Rgba8Image {
    let mut img = Rgba8Image::solid(64, 64, [v, v, v, 255]);
    let mut seed = 0x9e37_79b9u32;
    for px in img.data.chunks_mut(4) {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        let d = (seed % 61) as i32 - 30;
        let c = (i32::from(v) + d).clamp(0, 255) as u8;
        px[0] = c;
        px[1] = c;
        px[2] = c;
    }
    img
}

/// A 64² tangent-space normal map with texel-scale tilts of up to about 17° (shading detail
/// for the parity table: the whole-surface cache stores the shading normal per texel).
fn noise_normal() -> Rgba8Image {
    let mut img = Rgba8Image::neutral_normal(64);
    let mut seed = 0x6c07_8965u32;
    for px in img.data.chunks_mut(4) {
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            (seed % 77) as i32 - 38
        };
        px[0] = (128 + next()) as u8;
        px[1] = (128 + next()) as u8;
    }
    img
}

struct Run {
    pixels: Vec<u8>,
    /// The terrain's GPU time in the forward pass per frame, ms (empty unless the light asks
    /// for timing and the device has timestamps).
    forward_ms: Vec<f32>,
    handle: TerrainVtHandle,
    surface: RenderedSurface,
}

/// The light of a [`run_lit`] frame.
#[derive(Clone, Copy)]
struct Light {
    /// Sun travel direction and illuminance (lux).
    sun: ([f32; 3], f32),
    /// Planet-shine fill: direction toward the body and its lux.
    fill: Option<([f32; 3], f32)>,
    width: u32,
    height: u32,
    /// Camera position and target.
    eye: [f32; 3],
    target: [f32; 3],
    /// Terrain anisotropic filtering level of the frame (0 = isotropic).
    anisotropy: u8,
    /// The layer carries a texel-scale noise normal map too (the parity table's ground).
    detailed_normals: bool,
    /// Record the terrain's GPU time in the forward pass every frame (`Run::forward_ms`).
    timing: bool,
}

const DEFAULT_LIGHT: Light = Light {
    sun: ([-0.5, -0.6, 0.3], 20_000.0),
    fill: None,
    width: W,
    height: H,
    eye: EYE,
    target: [0.0, 0.0, 0.0],
    anisotropy: 0,
    detailed_normals: false,
    timing: false,
};

/// `frames` frames of the same view; the last frame's pixels.
fn run(vt: Option<VirtualTextureSettings>, debug_view: u32, frames: usize) -> Run {
    run_lit(vt, debug_view, frames, DEFAULT_LIGHT, |_, _, _| {})
}

/// [`run`] under `light`; `each(frame index, &mut scene, handle)` runs before every frame
/// (it may change the sun or the ambient; the handle's stats are the previous frame's).
fn run_lit(
    vt: Option<VirtualTextureSettings>,
    debug_view: u32,
    frames: usize,
    light: Light,
    mut each: impl FnMut(usize, &mut LabScene, &TerrainVtHandle),
) -> Run {
    let draw = draw_with_normals(vt, debug_view, light.detailed_normals);
    let handle = draw.vt_handle();
    let surface = draw.surface();
    let post = PostSettings {
        exposure_ev: 12.0,
        ..PostSettings::golden_deterministic()
    };
    let mut scene = LabScene {
        width: light.width,
        height: light.height,
        eye: light.eye,
        target: light.target,
        fov_y: 0.9,
        near: 0.5,
        far: 4000.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: true,
        exposure_ev: 12.0,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(post.clone()),
        directional: DirectionalLightUniform::new(light.sun.0, [1.0, 1.0, 1.0], light.sun.1),
        local_lights: Vec::new(),
        materials: Vec::new(),
        meshes: Vec::new(),
    };
    let mut quality =
        FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::DesktopHigh));
    quality.taau = false;
    // Isotropic unless the light asks (v0.1.7): the older fidelity tests run at 0. The parity
    // tests measure 4x and 8x too (ADR-10227: with one lookup at the long axis, Surface vs
    // uncached is SSIM 0.989 at 8x on the parity views; the two-lookup cache of ADR-192 read
    // 0.947 there).
    quality.terrain_budget.anisotropy = light.anisotropy;
    let mut renderer = FrameRenderer::new();
    renderer.set_outdoor(OutdoorParams {
        planet: AtmosphereParameters::from_preset(AtmospherePreset::Airless),
        sky_body: light.fill.map(|(direction, lux)| SkyBody {
            direction,
            fill_lux: Some(lux),
            ..SkyBody::jupiter_from_europa()
        }),
        ..OutdoorParams::default()
    });
    renderer.set_shared_draw(Some(Box::new(draw) as Box<dyn SharedPassDraw + Send + Sync>));
    let timing = light.timing && device().capabilities.timestamp_query;
    if timing {
        renderer.set_gpu_timing(device(), true);
    }
    let mut pixels = Vec::new();
    let mut forward_ms = Vec::new();
    for i in 0..frames {
        each(i, &mut scene, &handle);
        let mut frame = scene.as_frame_scene_with_quality(quality);
        frame.post = Some(&post);
        pixels = renderer.render_offscreen(device(), &frame).expect("frame").pixels;
        if timing {
            forward_ms.push(renderer.gpu_timings().shared_forward_ms);
        }
    }
    Run {
        pixels,
        forward_ms,
        handle,
        surface,
    }
}

fn supported() -> bool {
    let ok = device()
        .device
        .features()
        .contains(wgpu::Features::SHADER_EARLY_DEPTH_TEST);
    if !ok {
        eprintln!("SKIP: the device lacks SHADER_EARLY_DEPTH_TEST (the virtual texture stays off)");
    }
    ok
}

#[test]
fn the_bake_rebuilds_the_drawn_surface() {
    if !supported() {
        return;
    }
    // Debug view 96: map 1 holds fract(height), pyramid level, |n.y|, distance per texel.
    let r = run(Some(settings()), 96, 8);
    let layout = r.handle.layout().expect("layout");
    let pages = r.handle.resident_pages();
    assert!(pages.len() > 20, "only {} pages resident", pages.len());
    let terrain = map();
    let side = layout.page_texels + 2;
    let (mut n, mut close, mut worst) = (0usize, 0usize, 0.0f32);
    for &(lod, x, y) in pages.iter().filter(|p| p.0 <= 4).take(60) {
        let maps = r.handle.read_page(lod, x, y).expect("page");
        let mut points = Vec::new();
        for j in 0..side {
            for i in 0..side {
                points.push(layout.texel_xz(lod, x, y, i, j));
            }
        }
        let heights = r.surface.heights(&terrain, &points).expect("drawn surface");
        for (k, h) in heights.iter().enumerate() {
            let p = points[k];
            if !h.is_finite() || p[0].abs() > 250.0 || p[1].abs() > 250.0 {
                continue;
            }
            let baked = maps[1][k][0];
            let d = (baked - h.rem_euclid(1.0)).abs();
            let d = d.min(1.0 - d);
            n += 1;
            close += usize::from(d < 0.02);
            if d >= 0.02 && regia_core::brand::env_var_os("TERRAIN_VT_DUMP").is_some() {
                println!(
                    "bad lod {lod} page ({x},{y}) xz ({:.3},{:.3}) baked fract {:.3} m {:.3} ny {:.3} drawn {:.3}",
                    p[0], p[1], baked, maps[1][k][1], maps[1][k][2], h
                );
            }
            worst = worst.max(d);
        }
    }
    let share = close as f32 / n.max(1) as f32;
    println!(
        "{n} texels, {:.4} % within 2 cm of the drawn surface, worst {worst:.3} m",
        share * 100.0
    );
    assert!(n > 10_000, "too few texels checked: {n}");
    assert!(
        share > 0.999,
        "{:.4} % of texels within 2 cm (worst {worst} m)",
        share * 100.0
    );
}

#[test]
fn page_borders_are_crack_free() {
    if !supported() {
        return;
    }
    for cache in [VtCache::Relief, VtCache::Lighting, VtCache::Surface] {
        let r = run(Some(VirtualTextureSettings { cache, ..settings() }), 0, 8);
        let layout = r.handle.layout().expect("layout");
        let pages = r.handle.resident_pages();
        let p = layout.page_texels as usize;
        let side = p + 2;
        let mut pairs = 0;
        for &(lod, x, y) in &pages {
            if !pages.contains(&(lod, x + 1, y)) || !pages.contains(&(lod, x, y + 1)) {
                continue;
            }
            // Four maps, plus map E (the horizon slopes) in the whole-surface mode.
            let read = |lod, x, y| {
                let mut maps = r.handle.read_page(lod, x, y).expect("page").to_vec();
                if cache == VtCache::Surface {
                    maps.push(r.handle.read_page_horizon(lod, x, y).expect("map E"));
                }
                maps
            };
            let here = read(lod, x, y);
            let right = read(lod, x + 1, y);
            let below = read(lod, x, y + 1);
            for m in 0..here.len() {
                for j in 1..=p {
                    // This page's right border column = the right page's first payload column;
                    // this page's last payload column = the right page's left border column.
                    assert_eq!(
                        here[m][j * side + p + 1],
                        right[m][j * side + 1],
                        "map {m} lod {lod} ({x},{y}) row {j}"
                    );
                    assert_eq!(
                        here[m][j * side + p],
                        right[m][j * side],
                        "map {m} lod {lod} ({x},{y}) row {j}"
                    );
                    // The same downward.
                    assert_eq!(
                        here[m][(p + 1) * side + j],
                        below[m][side + j],
                        "map {m} lod {lod} ({x},{y}) col {j}"
                    );
                    assert_eq!(
                        here[m][p * side + j],
                        below[m][j],
                        "map {m} lod {lod} ({x},{y}) col {j}"
                    );
                }
            }
            pairs += 1;
            if pairs >= 12 {
                break;
            }
        }
        assert!(
            pairs >= 3,
            "{cache:?}: only {pairs} page pairs with both neighbors resident"
        );
    }
}

#[test]
fn a_held_view_converges_and_matches_the_uncached_frame() {
    if !supported() {
        return;
    }
    let off = run(None, 0, 20);
    let probe = run(Some(settings()), 96, 20);
    let diff_px = off
        .pixels
        .iter()
        .zip(&probe.pixels)
        .filter(|(a, b)| a.abs_diff(**b) > 8)
        .count();
    // The texture's debug view (96) recolours every pixel it serves: the VT pipeline draws.
    assert!(diff_px > 20_000, "debug view 96 changed only {diff_px} channels");
    let rgb = |px: &[u8]| -> Vec<[f32; 3]> {
        px.as_chunks::<4>()
            .0
            .iter()
            .map(|c| [c[0] as f32 / 255.0, c[1] as f32 / 255.0, c[2] as f32 / 255.0])
            .collect()
    };
    // Floors a little under what lavapipe measures (no TAA here, so the texel
    // reconstruction shows more than on the partner game plates).
    for (cache, floor) in [
        (VtCache::Lighting, 0.999),
        (VtCache::Relief, 0.995),
        (VtCache::Surface, 0.95),
    ] {
        let on = run(Some(VirtualTextureSettings { cache, ..settings() }), 0, 20);
        let stats = on.handle.stats().expect("stats");
        assert_eq!(
            stats.missing, 0,
            "{cache:?}: requested pages left unbaked: {stats:?}"
        );
        assert_eq!(
            stats.baked + stats.rebaked,
            0,
            "{cache:?}: a held view still bakes: {stats:?}"
        );
        assert!(
            stats.resident > 0 && stats.hit_rate > 0.99,
            "{cache:?}: {stats:?}"
        );
        let ssim = regia_render::compare::ssim(&rgb(&off.pixels), &rgb(&on.pixels), W, H);
        let max = off
            .pixels
            .iter()
            .zip(&on.pixels)
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap_or(0);
        println!("{cache:?} vs uncached: ssim {ssim:.5}, max |d| {max}");
        if let Some(dir) = regia_core::brand::env_var_os("TERRAIN_VT_PNG") {
            for (name, px) in [("off", &off.pixels), (&format!("{cache:?}") as &str, &on.pixels)] {
                let path = std::path::Path::new(&dir).join(format!("{name}.png"));
                if let Ok(file) = std::fs::File::create(&path) {
                    let mut encoder = png::Encoder::new(file, W, H);
                    encoder.set_color(png::ColorType::Rgba);
                    encoder.set_depth(png::BitDepth::Eight);
                    if let Ok(mut writer) = encoder.write_header() {
                        let _ = writer.write_image_data(px);
                    }
                }
            }
        }
        assert!(ssim > floor, "{cache:?}: ssim {ssim} under {floor}");
    }
}

/// Three frames of the default view with `TerrainBudget::virtual_texture` set to `want` in the
/// frame quality; the handle's settings afterwards.
fn profile_run(draw: TerrainSharedDraw, want: bool) -> Option<VirtualTextureSettings> {
    let handle = draw.vt_handle();
    let post = PostSettings::golden_deterministic();
    let scene = LabScene {
        width: W,
        height: H,
        eye: EYE,
        target: [0.0, 0.0, 0.0],
        fov_y: 0.9,
        near: 0.5,
        far: 4000.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: true,
        exposure_ev: 12.0,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(post.clone()),
        directional: DirectionalLightUniform::new([-0.5, -0.6, 0.3], [1.0, 1.0, 1.0], 20_000.0),
        local_lights: Vec::new(),
        materials: Vec::new(),
        meshes: Vec::new(),
    };
    let mut quality =
        FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::DesktopLow));
    quality.terrain_budget.virtual_texture = want;
    let mut frame = scene.as_frame_scene_with_quality(quality);
    frame.post = Some(&post);
    let mut renderer = FrameRenderer::new();
    renderer.set_shared_draw(Some(Box::new(draw) as Box<dyn SharedPassDraw + Send + Sync>));
    for _ in 0..3 {
        renderer.render_offscreen(device(), &frame).expect("frame");
    }
    handle.settings()
}

#[test]
fn the_profile_lever_drives_the_texture_until_the_host_chooses() {
    // ADR-157 addendum v0.1.2: `TerrainBudget::virtual_texture` turns the texture on with the
    // profile settings (both LODs: Desktop Low has no TAA); off without it; an explicit host
    // call (`None` included) wins over the profile.
    assert_eq!(
        profile_run(draw_without_host_choice(0), true),
        Some(VirtualTextureSettings::for_profile())
    );
    assert!(!VirtualTextureSettings::for_profile().stochastic_lod);
    assert_eq!(profile_run(draw_without_host_choice(0), false), None);
    assert_eq!(profile_run(draw(None, 0), true), None, "the host chose off");
    assert_eq!(
        profile_run(draw(Some(settings()), 0), false),
        Some(settings()),
        "the host chose its own settings"
    );
}

/// Mean Rec. 709 luma (0–255) per pixel of an RGBA8 frame.
fn luma(px: &[u8]) -> Vec<f32> {
    px.as_chunks::<4>()
        .0
        .iter()
        .map(|c| 0.2126 * f32::from(c[0]) + 0.7152 * f32::from(c[1]) + 0.0722 * f32::from(c[2]))
        .collect()
}

#[test]
fn vt_served_pixels_keep_the_horizon_visibility_of_the_fill() {
    // ADR-117 addendum v0.1.2. A fill-only frame: a near-black sun, and the planet-shine fill
    // 16° over the horizon, so the hills' sloped faces and valleys hide it wherever the
    // horizon toward it rises above 16° (`fill_horizon_vis`). Before map E the whole-surface
    // mode read "horizon not computed" there and lit those faces with the full fill.
    if !supported() {
        return;
    }
    let el = 16f32.to_radians();
    let light = Light {
        sun: ([-0.5, -0.6, 0.3], 1.0),
        fill: Some(([0.8 * el.cos(), el.sin(), 0.6 * el.cos()], 60_000.0)),
        ..DEFAULT_LIGHT
    };
    let off = run_lit(None, 0, 20, light, |_, _, _| {});
    let on = run_lit(Some(settings()), 0, 20, light, |_, _, _| {});
    let stats = on.handle.stats().expect("stats");
    assert!(
        stats.resident > 0 && stats.hit_rate > 0.99 && stats.missing == 0,
        "{stats:?}"
    );
    let (l_off, l_on) = (luma(&off.pixels), luma(&on.pixels));
    // The frame must show both lit and fill-hidden ground (else it tests nothing).
    let lit = l_off.iter().filter(|&&l| l > 40.0).count();
    let hidden = l_off.iter().filter(|&&l| l < 8.0).count();
    let n = l_off.len();
    println!("fill frame: {lit} lit, {hidden} dark of {n} pixels");
    // Where the uncached frame is dark (fill hidden), the cached one must be too.
    let mut brighter = 0usize;
    let mut sum = 0.0f64;
    for (a, b) in l_off.iter().zip(&l_on) {
        if *a < 8.0 {
            sum += f64::from(b - a);
            brighter += usize::from(b - a > 16.0);
        }
    }
    let mean = sum / hidden.max(1) as f64;
    let share = brighter as f64 / hidden.max(1) as f64;
    let rgb = |px: &[u8]| -> Vec<[f32; 3]> {
        px.as_chunks::<4>()
            .0
            .iter()
            .map(|c| [c[0] as f32 / 255.0, c[1] as f32 / 255.0, c[2] as f32 / 255.0])
            .collect()
    };
    let ssim = regia_render::compare::ssim(&rgb(&off.pixels), &rgb(&on.pixels), W, H);
    println!(
        "fill-hidden pixels: mean luma +{mean:.2}, {:.2} % brighter by > 16; ssim {ssim:.4}",
        share * 100.0
    );
    if let Some(dir) = regia_core::brand::env_var_os("TERRAIN_VT_PNG") {
        for (name, px) in [("fill_off", &off.pixels), ("fill_surface", &on.pixels)] {
            let path = std::path::Path::new(&dir).join(format!("{name}.png"));
            if let Ok(file) = std::fs::File::create(&path) {
                let mut encoder = png::Encoder::new(file, W, H);
                encoder.set_color(png::ColorType::Rgba);
                encoder.set_depth(png::BitDepth::Eight);
                if let Ok(mut writer) = encoder.write_header() {
                    let _ = writer.write_image_data(px);
                }
            }
        }
    }
    assert!(lit > n / 20 && hidden > n / 20, "{lit} lit, {hidden} dark of {n}");
    assert!(
        mean < 2.0,
        "fill-hidden pixels lit by the cache: mean luma +{mean:.2}"
    );
    assert!(
        share < 0.01,
        "{:.2} % of fill-hidden pixels lit by the cache",
        share * 100.0
    );
    assert!(ssim > 0.95, "ssim {ssim}");

    // Map E holds slopes where the hills rise around a texel (not the "not computed" −1000).
    let pages = on.handle.resident_pages();
    let (mut texels, mut computed) = (0usize, 0usize);
    for &(lod, x, y) in pages.iter().take(40) {
        for t in on.handle.read_page_horizon(lod, x, y).expect("map E") {
            texels += 1;
            computed += usize::from(t.iter().all(|v| v.is_finite() && *v > -999.0 && *v < 100.0));
        }
    }
    assert!(
        texels > 0 && computed * 10 > texels * 9,
        "{computed} of {texels} texels carry slopes"
    );
}

#[test]
fn a_jittering_sun_and_ambient_do_not_flush_and_a_sun_turn_does() {
    // A host re-sends the sun and the ambient every frame with float drift (a partner game's shell
    // recomputes them from a light focus that follows the camera): ±1e-4 rad on the sun and
    // ±1e-4 relative on its illuminance and the ambient must keep the pages (the content key's
    // hysteresis, `VT_SUN_TOLERANCE_RAD` = 0.1°); a 2° turn must flush.
    if !supported() {
        return;
    }
    let light = Light {
        width: 96,
        height: 54,
        ..DEFAULT_LIGHT
    };
    let base = [-0.5f32, -0.6, 0.3];
    let turn = |v: [f32; 3], rad: f32| {
        let (s, c) = rad.sin_cos();
        [v[0] * c - v[1] * s, v[0] * s + v[1] * c, v[2]]
    };
    let mut seed = 0x2545_f491u32;
    let mut flushes = Vec::new();
    let mut turn_flushed = None;
    let frames = 300;
    run_lit(Some(settings()), 0, frames + 2, light, |i, scene, handle| {
        // The previous frame's counters. Frames 0 and 1 set the cache up: frame 0 starts it
        // empty, and frame 1 sees the frame's sky irradiance map bound for the first time
        // (its scale is part of the key: the baked ground bounce reads it).
        let flushed = handle.stats().is_some_and(|s| s.flushed);
        if (3..=frames).contains(&i) && flushed {
            flushes.push(i - 1);
        }
        if i == frames + 1 {
            turn_flushed = Some(flushed);
        }
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        let j = (seed % 2001) as f32 / 1000.0 - 1.0;
        let sun = if i >= frames {
            turn(base, 2f32.to_radians())
        } else {
            turn(base, 1e-4 * j)
        };
        scene.directional = DirectionalLightUniform::new(sun, [1.0, 1.0, 1.0], 20_000.0 * (1.0 + 1e-4 * j));
        scene.ambient_lux = 500.0 * (1.0 + 1e-4 * j);
    });
    println!("flushes during the jitter: {flushes:?}; the 2° turn flushed: {turn_flushed:?}");
    assert!(
        flushes.is_empty(),
        "jitter flushed the cache at frames {flushes:?}"
    );
    assert_eq!(turn_flushed, Some(true), "a 2° sun turn kept the cache");
}

#[test]
fn the_map_edge_has_no_dark_seam() {
    // The texels of a page that hang over the map's edge (its border and the part of the
    // last pages past the heightfield) used to bake "no surface" (normal −1000, relief shadow
    // 0), and the bilinear filter blended them into the last real texels: a thin dark line
    // along the terrain's silhouette against what lies beyond the map (the arc-sweep's
    // Switchbacks flyover). The bake now clamps those texels onto the edge.
    if !supported() {
        return;
    }
    let light = Light {
        eye: [40.0, 30.0, 150.0],
        target: [0.0, 5.0, 256.0],
        ..DEFAULT_LIGHT
    };
    let off = run_lit(None, 0, 20, light, |_, _, _| {});
    let on = run_lit(Some(settings()), 0, 20, light, |_, _, _| {});
    let stats = on.handle.stats().expect("stats");
    assert!(stats.resident > 0 && stats.hit_rate > 0.99, "{stats:?}");
    let (l_off, l_on) = (luma(&off.pixels), luma(&on.pixels));
    let darker = l_off.iter().zip(&l_on).filter(|(a, b)| **a - **b > 40.0).count();
    println!("map edge: {darker} pixels more than 40 levels darker with the texture");
    if let Some(dir) = regia_core::brand::env_var_os("TERRAIN_VT_PNG") {
        for (name, px) in [("edge_off", &off.pixels), ("edge_surface", &on.pixels)] {
            let path = std::path::Path::new(&dir).join(format!("{name}.png"));
            if let Ok(file) = std::fs::File::create(&path) {
                let mut encoder = png::Encoder::new(file, W, H);
                encoder.set_color(png::ColorType::Rgba);
                encoder.set_depth(png::BitDepth::Eight);
                if let Ok(mut writer) = encoder.write_header() {
                    let _ = writer.write_image_data(px);
                }
            }
        }
    }
    assert!(
        darker < 20,
        "{darker} pixels darker by > 40 levels along the map edge"
    );
}

/// PSNR (dB, peak 255) of the RGB channels of two RGBA8 frames over the pixels `mask` keeps
/// (every pixel without one); `f64::INFINITY` when they are equal there.
fn psnr_rgb(a: &[u8], b: &[u8], mask: Option<&[bool]>) -> f64 {
    let (mut sum, mut n) = (0.0f64, 0usize);
    for (i, (pa, pb)) in a.as_chunks::<4>().0.iter().zip(b.as_chunks::<4>().0).enumerate() {
        if mask.is_some_and(|m| !m[i]) {
            continue;
        }
        for c in 0..3 {
            let d = f64::from(pa[c]) - f64::from(pb[c]);
            sum += d * d;
        }
        n += 3;
    }
    if n == 0 || sum == 0.0 {
        return f64::INFINITY;
    }
    10.0 * (255.0f64 * 255.0 / (sum / n as f64)).log10()
}

/// The pixels the texture serves in a view: debug view 96 recolours them.
fn served_mask(off: &[u8], probe: &[u8]) -> Vec<bool> {
    off.as_chunks::<4>()
        .0
        .iter()
        .zip(probe.as_chunks::<4>().0)
        .map(|(a, b)| (0..3).any(|c| a[c].abs_diff(b[c]) > 8))
        .collect()
}

/// One row of the quality-parity table (KI-WD-008): the whole-surface cache against the
/// per-pixel surface it stands in for, in one view.
struct ParityRow {
    /// Whole frame, dB.
    frame_db: f64,
    /// The pixels the texture serves, dB.
    served_db: f64,
    /// Share of the frame the texture serves.
    served: f64,
    /// Whole-frame SSIM (a cross-check: PSNR alone would reward a blurrier cache).
    ssim: f32,
    /// The per-pixel surface against itself (a second, independent renderer), dB: the
    /// device's run-to-run floor. `None` when the row skips it.
    floor_db: Option<f64>,
}

/// The view of the parity table: `mid` is the lab view (60–250 m), `wide` looks across the map
/// from higher up (100–400 m), the kind of view where a partner game's plates measured 30.8 / 31.4 dB.
fn parity_light(view: &str, anisotropy: u8) -> Light {
    let (eye, target) = match view {
        "wide" => ([0.0, 70.0, -200.0], [0.0, 0.0, 60.0]),
        _ => (EYE, [0.0, 0.0, 0.0]),
    };
    Light {
        eye,
        target,
        anisotropy,
        detailed_normals: true,
        ..DEFAULT_LIGHT
    }
}

fn parity_row(view: &str, anisotropy: u8, with_floor: bool) -> ParityRow {
    let vt = parity_settings();
    let light = parity_light(view, anisotropy);
    let off = run_lit(None, 0, 20, light, |_, _, _| {});
    let probe = run_lit(Some(vt), 96, 20, light, |_, _, _| {});
    let on = run_lit(Some(vt), 0, 20, light, |_, _, _| {});
    let mask = served_mask(&off.pixels, &probe.pixels);
    let served = mask.iter().filter(|m| **m).count() as f64 / mask.len().max(1) as f64;
    let stats = on.handle.stats().expect("stats");
    assert!(
        stats.missing == 0 && stats.resident > 0,
        "{view}, anisotropy {anisotropy}: requested pages left unbaked: {stats:?}"
    );
    assert!(
        served > 0.2,
        "{view}, anisotropy {anisotropy}: the texture serves only {served:.3} of the frame"
    );
    let rgb = |px: &[u8]| -> Vec<[f32; 3]> {
        px.as_chunks::<4>()
            .0
            .iter()
            .map(|c| [c[0] as f32 / 255.0, c[1] as f32 / 255.0, c[2] as f32 / 255.0])
            .collect()
    };
    let floor_db = with_floor.then(|| {
        let again = run_lit(None, 0, 20, light, |_, _, _| {});
        psnr_rgb(&off.pixels, &again.pixels, None)
    });
    ParityRow {
        frame_db: psnr_rgb(&off.pixels, &on.pixels, None),
        served_db: psnr_rgb(&off.pixels, &on.pixels, Some(&mask)),
        served,
        ssim: regia_render::compare::ssim(&rgb(&off.pixels), &rgb(&on.pixels), W, H),
        floor_db,
    }
}

/// The adapter's name, backend, driver and depth-test path, for the parity table's host columns.
/// `None` (after a printed reason) when the device cannot run the texture at all. DX12 and
/// Metal have no forced early depth tests: the late-depth path (ADR-2122) runs the same texture
/// there, so the table covers them too.
fn parity_device() -> Option<String> {
    let depth = VtDepthTest::of_device(&device().device.limits(), device().device.features());
    if depth == VtDepthTest::Unsupported {
        eprintln!("SKIP: the device cannot run the virtual texture ({depth:?})");
        return None;
    }
    let info = device().adapter.get_info();
    Some(format!(
        "{} | {:?} | {} | {depth:?}",
        info.name, info.backend, info.driver_info
    ))
}

fn print_row(label: &str, view: &str, anisotropy: u8, row: &ParityRow) {
    let floor = row
        .floor_db
        .map_or_else(|| "-".to_owned(), |db| format!("{db:.2} dB"));
    println!(
        "VT-PARITY | {label} | {view} | aniso {anisotropy} | frame {:.2} dB | served {:.2} dB \
         ({:.1} % served) | ssim {:.4} | per-pixel floor {floor}",
        row.frame_db,
        row.served_db,
        row.served * 100.0,
        row.ssim
    );
}

/// The parity table's texture: [`settings`] with room for every page the views ask for
/// (24² slots overflowed at anisotropy 4 in the mid view), on DX12 and Metal too (late depth).
fn parity_settings() -> VirtualTextureSettings {
    VirtualTextureSettings {
        cache: VtCache::Surface,
        atlas_slots: 48,
        late_depth_fallback: true,
        ..settings()
    }
}

/// What the whole-surface cache keeps against the per-pixel surface on the parity views at
/// Desktop Low's anisotropy (4), served pixels (ADR-10227). Before ADR-10227 its two
/// lookups along the footprint's long axis, each one LOD finer, measured 37.11 (mid) and
/// 35.45 dB (wide) on lavapipe, a 5090 and RADV alike; one lookup at the long axis' LOD
/// measures 42.78 and 38.43 dB.
const PARITY_ANISO_FLOOR_DB: f64 = 38.0;

#[test]
fn the_cache_keeps_parity_under_anisotropic_filtering() {
    // KI-WD-008 / ADR-10227. Desktop Low, where the texture is on by default, filters the
    // terrain at 4x: the cache must stay this close to the anisotropic per-pixel frame. The
    // floor is the early-depth path's, as the rest of this file (Vulkan; the texture's default
    // path). DX12's late-depth path measured 42.12 / 37.34 dB on an RTX 3080 Ti, a known issue
    // of ADR-10227 that `quality_parity_table` reports there.
    if !supported() {
        return;
    }
    let Some(label) = parity_device() else {
        return;
    };
    for view in ["mid", "wide"] {
        let row = parity_row(view, 4, false);
        print_row(&label, view, 4, &row);
        assert!(
            row.served_db >= PARITY_ANISO_FLOOR_DB,
            "{view}: served pixels {:.2} dB from the per-pixel surface, under {PARITY_ANISO_FLOOR_DB} dB",
            row.served_db
        );
    }
}

/// The full quality-parity table (KI-WD-008): every view at anisotropy 0, 4 and 8, with SSIM
/// and the device's run-to-run floor. A measurement, run by hand on each host (lavapipe takes
/// about 15 minutes): `terrain_vt --ignored --exact quality_parity_table --nocapture`.
#[test]
#[ignore = "measurement table, run by hand per host (ADR-10227)"]
fn quality_parity_table() {
    let Some(label) = parity_device() else {
        return;
    };
    let mut worst = f64::INFINITY;
    for view in ["mid", "wide"] {
        for anisotropy in [0u8, 4, 8] {
            let row = parity_row(view, anisotropy, true);
            print_row(&label, view, anisotropy, &row);
            worst = worst.min(row.served_db);
        }
    }
    println!("VT-PARITY worst served {worst:.2} dB");
}

/// The terrain's GPU time in the forward pass with and without the whole-surface cache, at
/// 1920 x 1080 in the mid view at anisotropy 0, 4 and 8 (ADR-10227). A measurement, run by hand
/// on a card (the median of the last 24 of 48 frames; nothing is compared):
/// `terrain_vt --ignored --exact vt_forward_cost_on_this_adapter --nocapture`.
#[test]
#[ignore = "GPU timing, run by hand on a card (ADR-10227)"]
fn vt_forward_cost_on_this_adapter() {
    let Some(label) = parity_device() else {
        return;
    };
    if !device().capabilities.timestamp_query {
        println!("VT-COST | {label} | no TIMESTAMP_QUERY on this device, nothing measured");
        return;
    }
    let median = |v: &[f32]| {
        let mut v = v[v.len() / 2..].to_vec();
        v.sort_by(f32::total_cmp);
        v.get(v.len() / 2).copied().unwrap_or(0.0)
    };
    for anisotropy in [0u8, 4, 8] {
        let light = Light {
            width: 1920,
            height: 1080,
            timing: true,
            ..parity_light("mid", anisotropy)
        };
        // The shipped profile's texture (Desktop Low's), baking fast enough to converge.
        let vt = VirtualTextureSettings {
            bakes_per_frame: 600,
            late_depth_fallback: true,
            ..VirtualTextureSettings::for_profile()
        };
        let off = run_lit(None, 0, 48, light, |_, _, _| {});
        let on = run_lit(Some(vt), 0, 48, light, |_, _, _| {});
        let stats = on.handle.stats().expect("stats");
        println!(
            "VT-COST | {label} | mid 1920x1080 | aniso {anisotropy} | terrain forward off {:.3} ms | \
             cache {:.3} ms | resident {} pages, missing {}",
            median(&off.forward_ms),
            median(&on.forward_ms),
            stats.resident,
            stats.missing
        );
    }
}

/// ADR-16665: a whole-surface atlas with `block_compress` renders within 35 dB of the same
/// atlas stored as RGBA16F. Host sizes are 256² × 40 and 256² × 12. Devices without BC skip
/// the frames and log why. The CPU reference encoders run in `regia_render` whether or not
/// this adapter has BC. `encode_ms` is printed and not asserted.
#[test]
fn compressed_surface_atlas_matches_the_rgba16f_atlas() {
    if !supported() {
        return;
    }
    let rgba = VirtualTextureSettings {
        atlas_slots: 8,
        bakes_per_frame: 64,
        rebakes_per_frame: 0,
        block_compress: false,
        ..settings()
    };
    let bc = VirtualTextureSettings {
        block_compress: true,
        ..rgba
    };
    assert_eq!(rgba.atlas_bytes(), 2_621_440);
    assert_eq!(bc.atlas_bytes(), 786_432);
    assert_eq!(rgba.atlas_bytes() * 12, bc.atlas_bytes() * 40);
    if !device()
        .device
        .features()
        .contains(wgpu::Features::TEXTURE_COMPRESSION_BC)
    {
        eprintln!("SKIP: the adapter lacks TEXTURE_COMPRESSION_BC; the terrain atlas stays RGBA16F");
        return;
    }
    let off = run(Some(rgba), 0, 8);
    let mut samples: Vec<(f32, u32)> = Vec::new();
    let on = run_lit(Some(bc), 0, 8, DEFAULT_LIGHT, |_i, _scene, handle| {
        if let Some(s) = handle.stats()
            && s.encode_ms > 0.0
        {
            samples.push((s.encode_ms, s.baked));
        }
    });
    let stats = on.handle.stats().expect("stats");
    if stats.encode_ms > 0.0 {
        samples.push((stats.encode_ms, stats.baked));
    }
    assert!(
        stats.block_compress,
        "BC was requested and the device has it, but the atlas stayed uncompressed: {stats:?}"
    );
    assert!(stats.resident > 0, "{stats:?}");
    let db = psnr_rgb(&off.pixels, &on.pixels, None);
    eprintln!(
        "VT-BCN | RGBA16F atlas {} bytes | BC3 atlas {} bytes | frame PSNR {db:.2} dB | resident {} | encode samples {:?}",
        rgba.atlas_bytes(),
        bc.atlas_bytes(),
        stats.resident,
        samples
    );
    assert!(
        db >= 35.0,
        "compressed atlas is {db:.2} dB from the RGBA16F atlas (floor 35 dB)"
    );
}
