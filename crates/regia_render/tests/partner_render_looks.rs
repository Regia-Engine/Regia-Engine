// SPDX-License-Identifier: MPL-2.0
//! A partner game engine requests R36, R44, R46 and R47 (ADR-10908) and R4 (ADR-11442), on lavapipe:
//!
//! - R44: an emission-only material ([`ShadingModel::Emissive`]) shows its emission and nothing
//!   the sun would add.
//! - R36: a material with its fog off keeps its colour inside dense fog; a sky-layer material is
//!   drawn only where no opaque surface is, even when it stands in front of one.
//! - R46: the HDR capture of a post-stack frame is finite and the size of the frame.
//! - R47: an image with `CpuRetention::AfterUpload` drops its bytes once uploaded, the renderer
//!   reports it resident, and a second renderer reloads it through its source.
//! - R4: linear distance fog is clear before its start, total past its end and partial between,
//!   on opaque and blended draws.
//! - R32: a detail normal on `DetailUv::WorldXz` keeps its slopes when UV0 turns (the per-tile
//!   atlas UV), where the UV0 detail turns with it. On `DetailUv::MeshUv1` (ADR-16444) the detail
//!   follows the mesh's second UV set: turned a quarter, it reads back as the UV0 detail turned.
//!   A vertical face above an authored triplanar slope samples the steep plane instead of the
//!   stretched world-XZ projection.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use regia_core::glam::Mat4;
use regia_render::shading_model::MaterialShading;
use regia_render::{
    ALPHA_BLEND, CpuRetention, DetailUv, DirectionalLightUniform, FogSettings, FrameMesh, FrameQuality,
    FrameRenderer, FrameScene, LabMaterial, LabVertex, MaterialImage, MaterialImages, PostSettings,
    ReloadedImage, RenderDevice, SharedImage,
};

const SIZE: u32 = 64;

/// A 4 x 4 m quad in the XZ plane, facing +Y.
fn quad() -> Vec<LabVertex> {
    [[-2.0f32, -2.0], [2.0, -2.0], [2.0, 2.0], [-2.0, 2.0]]
        .into_iter()
        .map(|[x, z]| LabVertex {
            position: [x, 0.0, z],
            normal: [0.0, 1.0, 0.0],
            uv: [(x + 2.0) / 4.0, (z + 2.0) / 4.0],
            tangent: [1.0, 0.0, 0.0, 1.0],
            color: [1.0; 4],
            joints: [0; 4],
            weights: [0.0; 4],
        })
        .collect()
}

/// One draw: a material at a translation, keyed `key`.
struct Item<'a> {
    key: u64,
    material: &'a LabMaterial,
    at: [f32; 3],
}

struct Look {
    fog: FogSettings,
    sun_lux: f32,
    post: Option<PostSettings>,
}

impl Default for Look {
    fn default() -> Self {
        Self {
            fog: FogSettings::default(),
            sun_lux: 0.0,
            post: None,
        }
    }
}

fn scene<'a>(items: &'a [Item<'a>], vertices: &'a [LabVertex], look: &'a Look) -> FrameScene<'a> {
    const INDICES: [u32; 6] = [0, 2, 1, 0, 3, 2];
    let meshes = items
        .iter()
        .map(|item| FrameMesh {
            is_static: false,
            mesh_key: item.key,
            material_key: item.key,
            object_key: item.key,
            vertices,
            indices: &INDICES,
            material: item.material,
            model: Mat4::from_translation(item.at.into()).to_cols_array_2d(),
            joints: &[],
            receiver_layer: 0,
            shadow: regia_render::ShadowCast::Off,
            uv1: &[],
            lod_dither: 0.0,
        })
        .collect();
    FrameScene {
        width: SIZE,
        height: SIZE,
        eye: [0.0, 3.0, 0.01],
        target: [0.0, 0.0, 0.0],
        fov_y: 1.1,
        near: 0.05,
        far: 50.0,
        depth_prepass: false,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 0.0,
        ambient_lux: 0.0,
        double_sided: true,
        post: look.post.as_ref(),
        fog: look.fog,
        directional: DirectionalLightUniform::new([0.0, -1.0, 0.0], [1.0, 1.0, 1.0], look.sun_lux),
        local_lights: &[],
        quality: FrameQuality::LAB,
        meshes,
    }
}

fn render(renderer: &mut FrameRenderer, device: &RenderDevice, items: &[Item<'_>], look: &Look) -> Vec<u8> {
    let vertices = quad();
    let frame = scene(items, &vertices, look);
    renderer.render_offscreen(device, &frame).expect("frame").pixels
}

fn pixel(pixels: &[u8], x: u32, y: u32) -> [u8; 4] {
    let i = ((y * SIZE + x) * 4) as usize;
    [pixels[i], pixels[i + 1], pixels[i + 2], pixels[i + 3]]
}

fn center(pixels: &[u8]) -> [u8; 4] {
    pixel(pixels, SIZE / 2, SIZE / 2)
}

/// Pixels whose `channel` dominates the other two by a clear margin.
fn dominated_by(pixels: &[u8], channel: usize) -> usize {
    pixels
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|p| {
            let c = i32::from(p[channel]);
            c > 120 && (0..3).filter(|&k| k != channel).all(|k| c > i32::from(p[k]) + 60)
        })
        .count()
}

fn device() -> RenderDevice {
    RenderDevice::headless().expect("headless device (lavapipe)")
}

/// Serialises device creation and teardown across this binary's test threads (ADR-1438).
static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn gpu_lock() -> std::sync::MutexGuard<'static, ()> {
    SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// White, rough, lit by a strong sun, with a red emission.
fn glowing_white() -> LabMaterial {
    LabMaterial {
        base_color: [1.0, 1.0, 1.0, 1.0],
        emissive: [0.6, 0.0, 0.0],
        emissive_intensity: 1.0,
        roughness: 1.0,
        ..LabMaterial::default()
    }
}

#[test]
fn an_emission_only_material_takes_no_light_but_keeps_its_emission() {
    let _gpu = gpu_lock();
    let device = device();
    let material = glowing_white();
    let look = Look {
        sun_lux: 3.0,
        ..Look::default()
    };
    let items = [Item {
        key: 1,
        material: &material,
        at: [0.0; 3],
    }];
    let mut renderer = FrameRenderer::new();
    let lit = center(&render(&mut renderer, &device, &items, &look));
    // The standard model: the sun lights the white surface, so green and blue are far from 0.
    assert!(lit[1] > 60 && lit[2] > 60, "lit white under the sun: {lit:?}");
    // The reference: the standard model with no light at all (no sun, no ambient, no IBL) shows
    // the emission alone.
    let dark = center(&render(
        &mut FrameRenderer::new(),
        &device,
        &items,
        &Look::default(),
    ));
    assert!(dark[0] > dark[1] + 60, "the emission is red: {dark:?}");
    renderer.set_material_shading([(1, MaterialShading::emissive())]);
    let glow = center(&render(&mut renderer, &device, &items, &look));
    assert_eq!(
        glow, dark,
        "emission only: the sun adds nothing to the white base"
    );
    assert_ne!(glow, lit);
}

#[test]
fn a_material_with_its_fog_off_keeps_its_colour_in_dense_fog() {
    let _gpu = gpu_lock();
    let device = device();
    let fogged = glowing_white();
    let clear = LabMaterial {
        fog: false,
        ..glowing_white()
    };
    let look = Look {
        fog: FogSettings {
            enabled: true,
            mode: regia_render::FogMode::Exponential,
            density: 1.5,
            height_falloff: 0.0,
            base_height: 0.0,
            color: [0.0, 0.3, 1.0],
            sky_inscatter: false,
            ..FogSettings::default()
        },
        ..Look::default()
    };
    let shading = || [(1, MaterialShading::emissive())];
    let mut renderer = FrameRenderer::new();
    renderer.set_material_shading(shading());
    let in_fog = center(&render(
        &mut renderer,
        &device,
        &[Item {
            key: 1,
            material: &fogged,
            at: [0.0; 3],
        }],
        &look,
    ));
    assert!(
        in_fog[2] > in_fog[0],
        "3 m of dense blue fog hides the red: {in_fog:?}"
    );
    // The reference: the same emission in a frame without fog.
    let mut renderer = FrameRenderer::new();
    renderer.set_material_shading(shading());
    let no_fog = center(&render(
        &mut renderer,
        &device,
        &[Item {
            key: 1,
            material: &fogged,
            at: [0.0; 3],
        }],
        &Look::default(),
    ));
    let mut renderer = FrameRenderer::new();
    renderer.set_material_shading(shading());
    let unfogged = center(&render(
        &mut renderer,
        &device,
        &[Item {
            key: 1,
            material: &clear,
            at: [0.0; 3],
        }],
        &look,
    ));
    assert_eq!(
        unfogged, no_fog,
        "fog off: the emission as in a frame without fog"
    );
    assert_ne!(unfogged, in_fog);
}

#[test]
fn the_sky_layer_shows_only_where_no_opaque_surface_is() {
    let _gpu = gpu_lock();
    let device = device();
    // Opaque red ground under the left half of the view.
    let ground = LabMaterial {
        base_color: [1.0, 0.0, 0.0, 1.0],
        unlit: true,
        ..LabMaterial::default()
    };
    // A green blended sheet much nearer the camera than the ground, over the whole view.
    let sheet = |sky_layer: bool| LabMaterial {
        base_color: [0.0, 1.0, 0.0, 1.0],
        unlit: true,
        alpha_mode: ALPHA_BLEND,
        sky_layer,
        ..LabMaterial::default()
    };
    let (in_front, sky) = (sheet(false), sheet(true));
    let frame = |renderer: &mut FrameRenderer, sheet: &LabMaterial| {
        render(
            renderer,
            &device,
            &[
                Item {
                    key: 1,
                    material: &ground,
                    at: [-2.0, 0.0, 0.0],
                },
                Item {
                    key: 2,
                    material: sheet,
                    at: [0.0, 1.0, 0.0],
                },
            ],
            &Look::default(),
        )
    };
    let mut renderer = FrameRenderer::new();
    let control = frame(&mut renderer, &in_front);
    assert_eq!(
        dominated_by(&control, 0),
        0,
        "control: the nearer blended sheet covers the ground"
    );
    assert_eq!(renderer.sky_layer_stats().drawn, 0);
    let mut renderer = FrameRenderer::new();
    let layered = frame(&mut renderer, &sky);
    let (red, green) = (dominated_by(&layered, 0), dominated_by(&layered, 1));
    let quarter = (SIZE * SIZE / 4) as usize;
    assert!(
        red > quarter && green > quarter,
        "sky layer: the ground covers it, the rest shows it (red {red}, green {green})"
    );
    let stats = renderer.sky_layer_stats();
    assert_eq!((stats.drawn, stats.ignored), (1, 0));
    // An opaque material cannot join the layer: it draws as before and is counted.
    let opaque_sky = LabMaterial {
        alpha_mode: regia_render::ALPHA_OPAQUE,
        ..sky.clone()
    };
    let mut renderer = FrameRenderer::new();
    let opaque = frame(&mut renderer, &opaque_sky);
    assert_eq!(dominated_by(&opaque, 0), 0, "drawn as an ordinary opaque sheet");
    assert_eq!(renderer.sky_layer_stats().ignored, 1);
}

#[test]
fn the_hdr_capture_of_a_post_frame_is_finite_and_frame_sized() {
    let _gpu = gpu_lock();
    let device = device();
    let material = glowing_white();
    let look = Look {
        sun_lux: 3.0,
        post: Some(PostSettings::golden_deterministic()),
        ..Look::default()
    };
    let items = [Item {
        key: 1,
        material: &material,
        at: [0.0; 3],
    }];
    let mut renderer = FrameRenderer::new();
    renderer.request_hdr_capture();
    render(&mut renderer, &device, &items, &look);
    let capture = renderer
        .take_hdr_capture(&device)
        .expect("readback")
        .expect("a post-stack frame has a linear HDR target");
    assert_eq!(capture.rgb.len(), (capture.width * capture.height) as usize);
    assert!(capture.width > 0 && capture.height > 0);
    assert_eq!(
        capture.non_finite_components(),
        0,
        "{:?}",
        capture.first_non_finite()
    );
    assert!(
        capture.rgb.iter().any(|c| c[0] > 0.0),
        "the lit surface is in the capture"
    );
    // Taken: a second take answers nothing until the next request.
    assert!(renderer.take_hdr_capture(&device).expect("readback").is_none());
}

fn red_image_bytes() -> Vec<u8> {
    [220u8, 30, 40, 255].repeat((SIZE * SIZE) as usize)
}

fn textured(image: SharedImage) -> LabMaterial {
    LabMaterial {
        base_color: [1.0, 1.0, 1.0, 1.0],
        unlit: true,
        images: MaterialImages {
            albedo: Some(MaterialImage::Shared(image)),
            ..MaterialImages::EMPTY
        },
        ..LabMaterial::default()
    }
}

#[test]
fn an_after_upload_image_drops_its_bytes_and_reloads_them_for_another_renderer() {
    let _gpu = gpu_lock();
    let device = device();
    let reloads = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&reloads);
    let image = SharedImage::rgba(SIZE, SIZE, red_image_bytes(), true)
        .expect("image")
        .with_reload(move || {
            counter.fetch_add(1, Ordering::Relaxed);
            Ok(ReloadedImage {
                rgba: red_image_bytes(),
                compressed: None,
            })
        })
        .cpu_retention(CpuRetention::AfterUpload);
    let identity = image.identity();
    let material = textured(image.clone());
    let items = [Item {
        key: 1,
        material: &material,
        at: [0.0; 3],
    }];
    assert!(image.source_resident(), "bytes in memory before the first upload");

    let mut first = FrameRenderer::new();
    let frame = center(&render(&mut first, &device, &items, &Look::default()));
    assert!(frame[0] > 180 && frame[0] > frame[1], "sampled: {frame:?}");
    assert!(first.image_resident(&image), "uploaded and held by this renderer");
    assert!(!image.source_resident(), "the CPU bytes went after the upload");
    assert_eq!(image.source_bytes(), 0);
    assert_eq!(
        reloads.load(Ordering::Relaxed),
        0,
        "the first upload had its bytes"
    );
    // A second frame binds the resident texture: no reload.
    render(&mut first, &device, &items, &Look::default());
    assert_eq!(reloads.load(Ordering::Relaxed), 0);

    // Another renderer (a recreated device draws the same way) needs them again.
    let mut second = FrameRenderer::new();
    assert!(!second.image_resident(&image));
    let again = center(&render(&mut second, &device, &items, &Look::default()));
    assert_eq!(again, frame, "the reloaded bytes draw the same image");
    assert_eq!(reloads.load(Ordering::Relaxed), 1);
    assert_eq!(image.reload_count(), 1);
    assert!(!image.source_resident(), "dropped again after the second upload");
    assert_eq!(image.identity(), identity, "the image kept its identity");
}

#[test]
fn a_kept_image_keeps_its_bytes_and_a_released_one_without_a_source_draws_the_placeholder() {
    let _gpu = gpu_lock();
    let device = device();
    let kept = SharedImage::rgba(SIZE, SIZE, red_image_bytes(), true).expect("image");
    assert_eq!(kept.retention(), CpuRetention::Keep);
    let material = textured(kept.clone());
    let items = [Item {
        key: 1,
        material: &material,
        at: [0.0; 3],
    }];
    let mut renderer = FrameRenderer::new();
    render(&mut renderer, &device, &items, &Look::default());
    assert!(renderer.image_resident(&kept));
    assert!(kept.source_resident(), "the default keeps the bytes (as before)");
    assert_eq!(kept.source_bytes(), (SIZE * SIZE * 4) as usize);

    // No reload source: the CPU source is retained so a second renderer or recreated device
    // uploads the valid image instead of drawing the placeholder.
    let once = SharedImage::rgba(SIZE, SIZE, red_image_bytes(), true)
        .expect("image")
        .cpu_retention(CpuRetention::AfterUpload);
    let material = textured(once.clone());
    let items = [Item {
        key: 1,
        material: &material,
        at: [0.0; 3],
    }];
    let mut first = FrameRenderer::new();
    let drawn = center(&render(&mut first, &device, &items, &Look::default()));
    assert!(drawn[0] > 180, "{drawn:?}");
    assert!(once.source_resident());
    assert_eq!(once.reload_source(), Ok(false));
    let mut second = FrameRenderer::new();
    let again = center(&render(&mut second, &device, &items, &Look::default()));
    assert_eq!(
        again, drawn,
        "unbacked AfterUpload retains its source for the second renderer"
    );
    assert!(second.image_resident(&once));

    // A reload source that fails on a later upload refuses cleanly and draws the placeholder.
    let broken = SharedImage::rgba(SIZE, SIZE, red_image_bytes(), true)
        .expect("image")
        .with_reload(|| Err("backing store gone".to_owned()))
        .cpu_retention(CpuRetention::AfterUpload);
    let broken_mat = textured(broken.clone());
    let broken_items = [Item {
        key: 2,
        material: &broken_mat,
        at: [0.0; 3],
    }];
    let mut third = FrameRenderer::new();
    let initial = center(&render(&mut third, &device, &broken_items, &Look::default()));
    assert!(initial[0] > 180, "{initial:?}");
    assert!(!broken.source_resident());
    let mut fourth = FrameRenderer::new();
    let placeholder = center(&render(&mut fourth, &device, &broken_items, &Look::default()));
    assert_ne!(placeholder, initial, "failed reload draws the slot's placeholder");
    assert!(!fourth.image_resident(&broken));
    assert!(broken.reload_source().is_err());
}

/// R4 (ADR-11442): linear distance fog. The quad's centre is ~3 m from the eye: a band that starts
/// past it leaves the emission exactly as without fog, a band that ends before it paints the fog
/// colour, and a band across it gives a partial mix. A blended draw takes the same amount.
#[test]
fn linear_fog_is_clear_before_start_total_past_end_and_partial_between() {
    let _gpu = gpu_lock();
    let device = device();
    let opaque = glowing_white();
    let blended = LabMaterial {
        alpha_mode: ALPHA_BLEND,
        ..glowing_white()
    };
    let blue = [0.0, 0.3, 1.0];
    let shot = |material: &LabMaterial, fog: FogSettings| {
        let mut renderer = FrameRenderer::new();
        renderer.set_material_shading([(1, MaterialShading::emissive())]);
        let look = Look {
            fog,
            ..Look::default()
        };
        center(&render(
            &mut renderer,
            &device,
            &[Item {
                key: 1,
                material,
                at: [0.0; 3],
            }],
            &look,
        ))
    };
    for (name, material) in [("opaque", &opaque), ("blended", &blended)] {
        let clear = shot(material, FogSettings::default());
        assert!(clear[0] > clear[2] + 60, "{name}: the emission is red: {clear:?}");
        let before = shot(material, FogSettings::linear(5.0, 10.0, blue));
        assert_eq!(
            before, clear,
            "{name}: nearer than start keeps its colour exactly"
        );
        let past = shot(material, FogSettings::linear(0.5, 1.0, blue));
        // The reference fog colour on screen: exponential fog so dense its amount is 1 at 3 m
        // (the display transform desaturates the blue, so compare frames, not a threshold).
        let total = shot(
            material,
            FogSettings {
                enabled: true,
                density: 50.0,
                height_falloff: 0.0,
                color: blue,
                ..FogSettings::default()
            },
        );
        for c in 0..3 {
            assert!(
                past[c].abs_diff(total[c]) <= 1,
                "{name}: past the end is the fog colour: {past:?} vs total fog {total:?}"
            );
        }
        assert!(past[2] > past[0] + 60, "{name}: blue fog hides the red: {past:?}");
        let across = shot(material, FogSettings::linear(1.0, 5.0, blue));
        assert!(
            across[0] < clear[0] && across[0] > past[0] && across[2] > clear[2] && across[2] < past[2],
            "{name}: inside the band is a partial mix: clear {clear:?} across {across:?} past {past:?}"
        );
        // Disabled linear fog is no fog.
        let off = shot(
            material,
            FogSettings {
                enabled: false,
                ..FogSettings::linear(0.5, 1.0, blue)
            },
        );
        assert_eq!(off, clear, "{name}: a disabled band changes nothing");
    }
}

/// The 4 x 4 m quad with its UV0 turned a quarter (u along +Z, v along -X) and the tangent
/// following +u: what a per-tile atlas UV does on the next tile.
fn turned_quad() -> Vec<LabVertex> {
    quad()
        .into_iter()
        .map(|v| LabVertex {
            uv: [v.uv[1], 1.0 - v.uv[0]],
            tangent: [0.0, 0.0, 1.0, 1.0],
            ..v
        })
        .collect()
}

/// R32 (ADR-11442): a detail normal tilted along the image's +u, under a sun from +X. With the
/// default `DetailUv::Uv0Scaled` the tilt follows UV0, so turning UV0 a quarter turns the slope
/// and changes the lit colour; with `DetailUv::WorldXz` the tilt stays along +X whatever UV0
/// does, and differs from a quad with no detail.
#[test]
fn a_world_xz_detail_normal_keeps_its_slopes_when_uv0_turns() {
    let _gpu = gpu_lock();
    let device = device();
    // Every texel tilted toward +u by ~37 degrees; alpha 255 is the full detail mask.
    let tilt = regia_render::LabTexture {
        width: 4,
        height: 4,
        rgba: [204u8, 128, 230, 255].repeat(16),
    };
    let material = |detail_uv: Option<DetailUv>| {
        let mut m = LabMaterial {
            base_color: [0.8, 0.8, 0.8, 1.0],
            roughness: 1.0,
            ..LabMaterial::default()
        };
        if let Some(detail_uv) = detail_uv {
            m.detail_normal = Some(tilt.clone());
            m.hard_surface.detail_normal_strength = 1.0;
            m.hard_surface.detail_uv_scale = [0.25, 0.25];
            m.hard_surface.detail_uv = detail_uv;
        }
        m
    };
    // Half the other tests' sun keeps the lit grey in the display transform's middle.
    let look = Look {
        sun_lux: 1.5,
        ..Look::default()
    };
    let sun_from_x =
        |look: &Look| DirectionalLightUniform::new([-0.8, -0.6, 0.0], [1.0, 1.0, 1.0], look.sun_lux);
    let shot = |material: &LabMaterial, vertices: &[LabVertex]| {
        let items = [Item {
            key: 1,
            material,
            at: [0.0; 3],
        }];
        let mut frame = scene(&items, vertices, &look);
        frame.directional = sun_from_x(&look);
        center(
            &FrameRenderer::new()
                .render_offscreen(&device, &frame)
                .expect("frame")
                .pixels,
        )
    };
    let (straight, turned) = (quad(), turned_quad());
    let plain = shot(&material(None), &straight);
    let uv0 = material(Some(DetailUv::Uv0Scaled));
    let (uv0_a, uv0_b) = (shot(&uv0, &straight), shot(&uv0, &turned));
    assert!(
        uv0_a[0].abs_diff(uv0_b[0]) > 8,
        "UV0 detail turns with UV0: {uv0_a:?} vs {uv0_b:?}"
    );
    let planar = material(Some(DetailUv::WorldXz { origin: [-2.0, -2.0] }));
    let (xz_a, xz_b) = (shot(&planar, &straight), shot(&planar, &turned));
    for c in 0..3 {
        assert!(
            xz_a[c].abs_diff(xz_b[c]) <= 1,
            "world XZ detail ignores UV0's turn: {xz_a:?} vs {xz_b:?}"
        );
    }
    assert!(
        xz_a[0] > plain[0] + 8,
        "tilted toward the sun (+X): brighter than no detail: {xz_a:?} vs {plain:?}"
    );
    // On the straight quad (UV0's +u is +X) both modes tilt the same way.
    assert!(xz_a[0].abs_diff(uv0_a[0]) <= 2, "{xz_a:?} vs {uv0_a:?}");
}

/// An 8 x 8 detail image of pseudo-random texels (a fixed linear congruential sequence): the
/// normals tilt up to ~40 degrees in every direction and the albedo swings around its 0.5 center,
/// so no quarter turn of it matches itself.
fn scrambled_detail() -> (regia_render::LabTexture, regia_render::LabTexture) {
    let mut state = 0x2545_f491_u32;
    let mut next = move || {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (state >> 24) as u8
    };
    let (mut normal, mut albedo) = (Vec::new(), Vec::new());
    for _ in 0..64 {
        let (x, y) = (next() / 2 + 64, next() / 2 + 64);
        normal.extend([x, y, 220, 255]);
        let grey = next() / 2 + 64;
        albedo.extend([grey, grey, grey, 255]);
    }
    let texture = |rgba| regia_render::LabTexture {
        width: 8,
        height: 8,
        rgba,
    };
    (texture(normal), texture(albedo))
}

/// The quad's UV0 turned a quarter about +Y (`(x, z)` → `(z, -x)`): the UV0 a world point has in
/// the straight quad is the UV1 its turned image has (`uv1 = (1 - v0, u0)`).
fn quarter_turned_uv1(vertices: &[LabVertex]) -> Vec<[f32; 2]> {
    vertices.iter().map(|v| [1.0 - v.uv[1], v.uv[0]]).collect()
}

/// A material with the scrambled detail normal and albedo on `detail_uv`.
fn scrambled_material(detail_uv: DetailUv) -> LabMaterial {
    let (normal, albedo) = scrambled_detail();
    let mut m = LabMaterial {
        base_color: [0.8, 0.8, 0.8, 1.0],
        roughness: 1.0,
        detail_normal: Some(normal),
        detail_albedo: Some(albedo),
        ..LabMaterial::default()
    };
    m.hard_surface.detail_normal_strength = 1.0;
    m.hard_surface.detail_albedo_strength = 1.0;
    m.hard_surface.detail_uv_scale = [1.0, 1.0];
    m.hard_surface.detail_uv = detail_uv;
    m
}

/// One frame of the quad under the scrambled detail material, its UV1 `uv1`, lit by a sun
/// travelling along `sun`, seen from straight above (the eye's 1 mm offset only orients the view:
/// image +x is world +X, image +y is world +Z).
///
/// A flat 4 lux ambient lifts the darkest detail texels off near-black. The ambient depends only
/// on the shading normal's height, so it is the same for a shot and its quarter-turned twin. On
/// software rasterizers the bilinear filter of the turned detail normal can round one sample a
/// step differently at mirrored sub-texel positions; near black the sRGB curve is steep enough to
/// turn that step into several output levels. With the ambient floor the same rounding stays
/// within one level.
fn detail_shot(device: &RenderDevice, material: &LabMaterial, uv1: &[[f32; 2]], sun: [f32; 3]) -> Vec<u8> {
    let look = Look {
        sun_lux: 1.5,
        ..Look::default()
    };
    let vertices = quad();
    let items = [Item {
        key: 1,
        material,
        at: [0.0; 3],
    }];
    let mut frame = scene(&items, &vertices, &look);
    frame.eye = [0.0, 3.0, 0.001];
    frame.ambient_lux = 4.0;
    frame.directional = DirectionalLightUniform::new(sun, [1.0, 1.0, 1.0], look.sun_lux);
    for mesh in &mut frame.meshes {
        mesh.uv1 = uv1;
    }
    FrameRenderer::new()
        .render_offscreen(device, &frame)
        .expect("frame")
        .pixels
}

/// The largest channel difference between `b` at each pixel and `a` at the pixel `map` gives.
fn worst_mapped_difference(a: &[u8], b: &[u8], map: impl Fn(u32, u32) -> (u32, u32)) -> u8 {
    let mut worst = 0;
    for y in 0..SIZE {
        for x in 0..SIZE {
            let (ax, ay) = map(x, y);
            let (pa, pb) = (pixel(a, ax, ay), pixel(b, x, y));
            for c in 0..3 {
                worst = worst.max(pa[c].abs_diff(pb[c]));
            }
        }
    }
    worst
}

/// Partner request R32 (ADR-16444): a mesh whose UV1 is its UV0 turned a quarter, with its detail
/// maps on `DetailUv::MeshUv1` and the sun turned the same quarter, reads back as the UV0 detail
/// image turned a quarter: the detail albedo lands on the turned texels and the detail normal
/// tilts along UV1's own tangent frame (derived per pixel), so the shading turns with it.
#[test]
fn a_mesh_uv1_detail_turned_a_quarter_reads_back_as_the_uv0_detail_turned() {
    let _gpu = gpu_lock();
    let device = device();
    let sun = [-0.8, -0.6, 0.0];
    // The same quarter turn about +Y as the UV1: (x, z) → (z, -x).
    let turned_sun = [0.0, -0.6, 0.8];
    let uv0 = detail_shot(&device, &scrambled_material(DetailUv::Uv0Scaled), &[], sun);
    let uv1 = quarter_turned_uv1(&quad());
    let on_uv1 = detail_shot(&device, &scrambled_material(DetailUv::MeshUv1), &uv1, turned_sun);
    // World (x, z) at image (x, y) turns to (z, -x): the UV0 frame's pixel (x, y) is the UV1
    // frame's pixel (y, 63 - x), so the UV1 frame's pixel (x, y) is the UV0 frame's (63 - y, x).
    let last = SIZE - 1;
    let turned = worst_mapped_difference(&uv0, &on_uv1, |x, y| (last - y, x));
    assert!(
        turned <= 3,
        "the UV1 detail is the UV0 detail turned a quarter (worst channel difference {turned})"
    );
    // The detail is not symmetric under the turn, so the check above can fail: compared without
    // the turn, the frames differ.
    let unturned = worst_mapped_difference(&uv0, &on_uv1, |x, y| (x, y));
    assert!(
        unturned > 24,
        "the scrambled detail differs from itself turned (worst channel difference {unturned})"
    );
}

/// `DetailUv::MeshUv1` on a mesh whose UV1 equals its UV0 draws what `DetailUv::Uv0Scaled` draws
/// (the derived frame matches the mesh tangents along UV0); on a mesh without UV1 it falls back to
/// UV0 and draws the same.
#[test]
fn a_mesh_uv1_detail_matches_uv0_when_the_sets_agree_and_falls_back_without_uv1() {
    let _gpu = gpu_lock();
    let device = device();
    let sun = [-0.8, -0.6, 0.0];
    let uv0 = detail_shot(&device, &scrambled_material(DetailUv::Uv0Scaled), &[], sun);
    let same: Vec<[f32; 2]> = quad().iter().map(|v| v.uv).collect();
    let mesh_uv1 = scrambled_material(DetailUv::MeshUv1);
    let agreeing = detail_shot(&device, &mesh_uv1, &same, sun);
    let worst = worst_mapped_difference(&uv0, &agreeing, |x, y| (x, y));
    assert!(
        worst <= 3,
        "UV1 = UV0 draws the UV0 detail (worst channel difference {worst})"
    );
    let fallback = detail_shot(&device, &mesh_uv1, &[], sun);
    let worst = worst_mapped_difference(&uv0, &fallback, |x, y| (x, y));
    assert_eq!(worst, 0, "no UV1: the detail reads UV0");
}

/// A 4 x 4 m wall in the YZ plane, facing +X.
fn cliff_quad() -> Vec<LabVertex> {
    [[-2.0f32, -2.0], [2.0, -2.0], [2.0, 2.0], [-2.0, 2.0]]
        .into_iter()
        .map(|[y, z]| LabVertex {
            position: [0.0, y, z],
            normal: [1.0, 0.0, 0.0],
            uv: [(z + 2.0) / 4.0, (y + 2.0) / 4.0],
            tangent: [0.0, 0.0, 1.0, 1.0],
            color: [1.0; 4],
            joints: [0; 4],
            weights: [0.0; 4],
        })
        .collect()
}

/// Checker albedo and a flat full-mask normal on world XZ. `triplanar` authors a slope below a
/// vertical face, so the cliff blends to the YZ plane. The default slope never blends.
fn checker_detail(triplanar: bool) -> LabMaterial {
    let mut albedo = Vec::new();
    let mut normal = Vec::new();
    for y in 0u32..8 {
        for x in 0u32..8 {
            let on = (x + y).is_multiple_of(2);
            let (r, g, b) = if on { (220, 30, 30) } else { (30, 30, 220) };
            albedo.extend([r, g, b, 255]);
            normal.extend([128, 128, 255, 255]);
        }
    }
    let texture = |rgba| regia_render::LabTexture {
        width: 8,
        height: 8,
        rgba,
    };
    let mut m = LabMaterial {
        base_color: [0.55, 0.55, 0.55, 1.0],
        roughness: 1.0,
        detail_albedo: Some(texture(albedo)),
        detail_normal: Some(texture(normal)),
        ..LabMaterial::default()
    };
    m.hard_surface.detail_albedo_strength = 1.0;
    m.hard_surface.detail_normal_strength = 1.0;
    m.hard_surface.detail_uv_scale = [0.5, 0.5];
    m.hard_surface.detail_uv = DetailUv::WorldXz { origin: [-2.0, -2.0] };
    if triplanar {
        m.hard_surface.detail_triplanar_slope = 0.6;
        m.hard_surface.detail_triplanar_width = 0.25;
    }
    m
}

fn detail_view(
    device: &RenderDevice,
    material: &LabMaterial,
    vertices: &[LabVertex],
    eye: [f32; 3],
) -> Vec<u8> {
    let look = Look {
        sun_lux: 1.5,
        ..Look::default()
    };
    let items = [Item {
        key: 1,
        material,
        at: [0.0; 3],
    }];
    let mut frame = scene(&items, vertices, &look);
    frame.eye = eye;
    frame.ambient_lux = 4.0;
    frame.directional = DirectionalLightUniform::new([-0.8, -0.6, 0.0], [1.0, 1.0, 1.0], look.sun_lux);
    FrameRenderer::new()
        .render_offscreen(device, &frame)
        .expect("frame")
        .pixels
}

/// Largest RGB difference inside the central window, so a sky border does not decide the check.
fn worst_inner(a: &[u8], b: &[u8]) -> u8 {
    let mut worst = 0;
    for y in 16..48 {
        for x in 16..48 {
            let (pa, pb) = (pixel(a, x, y), pixel(b, x, y));
            for c in 0..3 {
                worst = worst.max(pa[c].abs_diff(pb[c]));
            }
        }
    }
    worst
}

fn dump_detail_png(name: &str, pixels: &[u8]) {
    let Some(dir) = regia_core::brand::env_var_os("DETAIL_CLIFF_DUMP") else {
        return;
    };
    let path = std::path::Path::new(&dir).join(name);
    let Ok(file) = std::fs::File::create(&path) else {
        return;
    };
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), SIZE, SIZE);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    if let Ok(mut writer) = encoder.write_header() {
        let _ = writer.write_image_data(pixels);
    }
}

/// A vertical face stretches a world-XZ detail map (one world axis is constant). Authoring a
/// triplanar slope replaces that sample with the steep plane. A horizontal face stays on the
/// planar projection, so the two materials agree there.
#[test]
fn a_steep_face_blends_world_xz_detail_to_triplanar() {
    let _gpu = gpu_lock();
    let device = device();
    let planar = checker_detail(false);
    let steep = checker_detail(true);
    let flat_eye = [0.0, 2.2, 0.001];
    let cliff_eye = [2.2, 0.0, 0.001];
    let flat_planar = detail_view(&device, &planar, &quad(), flat_eye);
    let flat_tri = detail_view(&device, &steep, &quad(), flat_eye);
    let cliff_planar = detail_view(&device, &planar, &cliff_quad(), cliff_eye);
    let cliff_tri = detail_view(&device, &steep, &cliff_quad(), cliff_eye);
    dump_detail_png("steep-flat-planar.png", &flat_planar);
    dump_detail_png("steep-flat-triplanar.png", &flat_tri);
    dump_detail_png("steep-cliff-planar.png", &cliff_planar);
    dump_detail_png("steep-cliff-triplanar.png", &cliff_tri);
    let flat = worst_inner(&flat_planar, &flat_tri);
    assert!(
        flat <= 2,
        "a horizontal face stays planar when the triplanar slope is above it (worst {flat})"
    );
    let cliff = worst_inner(&cliff_planar, &cliff_tri);
    assert!(
        cliff > 24,
        "a vertical face leaves the stretched world-XZ sample (worst {cliff})"
    );
}

fn median_ms(values: &mut [f32]) -> f32 {
    values.sort_by(|a, b| a.total_cmp(b));
    values[values.len() / 2]
}

/// GPU frame and forward-pass times for a 640 x 360 cliff, planar world XZ against an authored
/// triplanar slope. Prints only. Timestamps come from the frame the readback just waited on.
#[test]
#[ignore = "timing print for the report; no assertion on time"]
fn steep_detail_triplanar_cost() {
    let _gpu = gpu_lock();
    let device = device();
    let planar = checker_detail(false);
    let steep = checker_detail(true);
    let vertices = cliff_quad();
    let look = Look {
        sun_lux: 1.5,
        ..Look::default()
    };
    let shot = |renderer: &mut FrameRenderer, material: &LabMaterial| {
        let items = [Item {
            key: 1,
            material,
            at: [0.0; 3],
        }];
        let mut frame = scene(&items, &vertices, &look);
        frame.width = 640;
        frame.height = 360;
        frame.eye = [2.2, 0.0, 0.001];
        frame.ambient_lux = 4.0;
        frame.directional = DirectionalLightUniform::new([-0.8, -0.6, 0.0], [1.0, 1.0, 1.0], look.sun_lux);
        renderer.render_offscreen(&device, &frame).expect("frame");
        let timings = renderer.gpu_timings();
        (timings.frame_ms, timings.forward_ms)
    };
    let mut renderer = FrameRenderer::new();
    renderer.set_gpu_timing(&device, true);
    for _ in 0..2 {
        shot(&mut renderer, &planar);
        shot(&mut renderer, &steep);
    }
    let mut planar_frame = Vec::new();
    let mut planar_forward = Vec::new();
    let mut steep_frame = Vec::new();
    let mut steep_forward = Vec::new();
    for _ in 0..12 {
        let (frame_ms, forward_ms) = shot(&mut renderer, &planar);
        planar_frame.push(frame_ms);
        planar_forward.push(forward_ms);
        let (frame_ms, forward_ms) = shot(&mut renderer, &steep);
        steep_frame.push(frame_ms);
        steep_forward.push(forward_ms);
    }
    println!(
        "steep_detail_triplanar_cost planar frame_ms {:.3} forward_ms {:.3}",
        median_ms(&mut planar_frame),
        median_ms(&mut planar_forward)
    );
    println!(
        "steep_detail_triplanar_cost triplanar frame_ms {:.3} forward_ms {:.3}",
        median_ms(&mut steep_frame),
        median_ms(&mut steep_forward)
    );
}

#[test]
fn a_preupload_evicted_albedo_draws_the_same_pixels_from_its_backing_file() {
    use regia_render::host_memory::{HostMemoryBudget, set_host_budget_override};
    let _gpu = gpu_lock();
    let device = device();
    let dir = regia_test_utils::unique_temp_dir("preupload-albedo");
    std::fs::create_dir_all(&dir).expect("fixture dir");
    let path = dir.join("albedo.rgba");
    std::fs::write(&path, red_image_bytes()).expect("write backing");
    let image = SharedImage::rgba(SIZE, SIZE, red_image_bytes(), true)
        .expect("image")
        .with_reload(move || {
            Ok(ReloadedImage {
                rgba: std::fs::read(&path).map_err(|e| e.to_string())?,
                compressed: None,
            })
        })
        .cpu_retention(CpuRetention::AfterUpload);
    let material = textured(image.clone());
    set_host_budget_override(Some(HostMemoryBudget {
        cpu_mesh_bytes: u64::MAX,
        cpu_texture_bytes: 0,
    }));
    let was_evicted = !image.source_resident();
    set_host_budget_override(None);
    assert!(was_evicted, "pressure must release the source before any submit");

    let draw = |material: &LabMaterial| {
        render(
            &mut FrameRenderer::new(),
            &device,
            &[Item {
                key: 1,
                material,
                at: [0.0; 3],
            }],
            &Look::default(),
        )
    };
    let reference = textured(SharedImage::rgba(SIZE, SIZE, red_image_bytes(), true).expect("control"));
    let expected = draw(&reference);
    assert!(center(&expected)[0] > 180, "visible red albedo");
    assert_eq!(draw(&material), expected);
    assert_eq!(image.reload_count(), 1);
    assert!(!image.source_resident());
    std::fs::remove_dir_all(dir).expect("remove fixture");
}
