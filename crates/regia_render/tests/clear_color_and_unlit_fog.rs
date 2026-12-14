// SPDX-License-Identifier: MPL-2.0
//! A solid clear color and fogged unlit surfaces (ADR-14510).
//!
//! - `ClearMode::Color(c)` fills the background with `c`, linear display-referred like
//!   `FogSettings::color`: it prints as `c` would after the exposure, through the same display
//!   transform as every other pixel, so a frame with no geometry reads back that one color at every
//!   pixel, whatever the exposure, with the post stack on or off.
//! - A mesh with the `UnlitFog` marker shows texture × base color × vertex color with no lighting,
//!   like an unlit material, and then takes the view's fog: close up it reads its own color, far
//!   away what the fog reads on a lit surface (the fog color through the display transform), which
//!   is also what a solid clear of the fog color reads, so the two meet without a seam. A plain
//!   unlit material keeps ignoring fog.
//!
//! The ECS path extracts the frame; the image tests need a headless device (lavapipe).

use std::sync::Arc;

use regia_app::prelude::*;
use regia_render::{
    AntiAliasing, Camera, ClearMode, CpuMaterial, CpuMesh, DEFAULT_LOOK_CONTRAST, DEFAULT_LOOK_SATURATION,
    ExtractedFrame, FogSettings, FrameRenderer, LabVertex, LodViewport, MeshRenderer, RenderDevice,
    RenderProfilePreset, RenderSettings, UnlitFog, ViewVisibilityStats, display_look, extract_frame,
    tonemap_agx, update_view_visibility,
};
use regia_scene::Transform;
use regia_scene::propagate::propagate_transforms;

const WIDTH: u32 = 64;
const HEIGHT: u32 = 48;
/// The clear color under test (linear display-referred).
const CLEAR: [f32; 4] = [0.2, 0.4, 0.8, 1.0];
/// The quad's vertex color (linear).
const VERTEX: [f32; 4] = [0.9, 0.3, 0.1, 1.0];
/// The fog color (linear display-referred).
const FOG: [f32; 3] = [0.25, 0.6, 0.35];

/// The forward shaders' encode of one linear channel for the offscreen `Rgba8Unorm` target (the 2.2
/// power of `utils.wgsl` `encode_srgb`).
fn encode_srgb(linear: f32) -> f32 {
    linear.clamp(0.0, 1.0).powf(1.0 / 2.2)
}

/// The 8-bit value of a display-encoded channel.
fn to_u8(display: f32) -> i32 {
    (display.clamp(0.0, 1.0) * 255.0).round() as i32
}

/// What the default display transform (AgX plus the default look) prints `rgb` as.
fn displayed(rgb: [f32; 3]) -> [i32; 3] {
    display_look(tonemap_agx(rgb), DEFAULT_LOOK_CONTRAST, DEFAULT_LOOK_SATURATION).map(to_u8)
}

/// What an unlit surface of linear `rgb` reads back as (sRGB-encoded, no tonemap).
fn unlit(rgb: [f32; 3]) -> [i32; 3] {
    rgb.map(|c| to_u8(encode_srgb(c)))
}

/// An app with propagation in `PostUpdate`, extraction in `Render`, the `DesktopHigh` profile with
/// `post` and `fog` overriding its defaults, and a 64×48 viewport.
fn app(post_enabled: bool, fog: Option<FogSettings>) -> App {
    let mut app = App::new();
    app.init_resource::<ExtractedFrame>();
    app.init_resource::<ViewVisibilityStats>();
    let mut settings = RenderSettings::from_profile(RenderProfilePreset::DesktopHigh);
    settings.post.enabled = post_enabled;
    settings.post.bloom = false;
    settings.post.vignette = 0.0;
    settings.post.film_grain = 0.0;
    if let Some(fog) = fog {
        settings.fog = fog;
    }
    app.insert_resource(settings);
    app.insert_resource(LodViewport {
        width: WIDTH,
        height: HEIGHT,
    });
    app.add_systems(PostUpdate, propagate_transforms);
    app.add_systems(Render, (extract_frame, update_view_visibility).chain());
    app
}

/// A camera at the origin looking down −Z with a pinned exposure.
fn spawn_camera(app: &mut App, clear: ClearMode, exposure_ev: f32) {
    app.world_mut().spawn((
        Transform::default(),
        Camera {
            clear,
            exposure_ev: Some(exposure_ev),
            ..Camera::default()
        },
    ));
}

/// A square of half-size `half` meters facing +Z at depth `distance`, colored `VERTEX`.
fn quad(half: f32, distance: f32) -> Arc<CpuMesh> {
    let corners = [[-half, -half], [half, -half], [half, half], [-half, half]];
    let vertices = corners
        .iter()
        .map(|&[x, y]| {
            let mut v = LabVertex::from_pos_normal_uv([x, y, -distance], [0.0, 0.0, 1.0], [0.0, 0.0]);
            v.color = VERTEX;
            v
        })
        .collect();
    Arc::new(CpuMesh {
        vertices,
        indices: vec![0, 1, 2, 0, 2, 3],
    })
}

/// Renders the first frame of `app` on `device` and returns its RGBA8 pixels.
fn render(device: &RenderDevice, app: &mut App) -> Vec<u8> {
    app.update();
    let extracted = app.world_mut().resource_mut::<ExtractedFrame>();
    let keys = extracted.unlit_fog_keys.clone();
    let scene = extracted.frame_scene(0, WIDTH, HEIGHT);
    let mut renderer = FrameRenderer::new();
    renderer.set_unlit_fog(keys);
    renderer.render_offscreen(device, &scene).expect("frame").pixels
}

/// The shared headless device (lavapipe on CI).
fn device() -> RenderDevice {
    match RenderDevice::shared_headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    }
}

/// The center pixel's RGB.
fn center(pixels: &[u8]) -> [i32; 3] {
    let i = ((HEIGHT / 2 * WIDTH + WIDTH / 2) * 4) as usize;
    [
        i32::from(pixels[i]),
        i32::from(pixels[i + 1]),
        i32::from(pixels[i + 2]),
    ]
}

fn assert_close(label: &str, got: [i32; 3], want: [i32; 3], tolerance: i32) {
    let off = got
        .iter()
        .zip(&want)
        .map(|(g, w)| (g - w).abs())
        .max()
        .unwrap_or(0);
    assert!(
        off <= tolerance,
        "{label}: read {got:?}, want {want:?} (±{tolerance})"
    );
}

/// A frame with no geometry under `ClearMode::Color` reads back the color's display value at
/// every pixel, at two exposures 12 EV apart, with the post stack on and off.
#[test]
fn clear_color_fills_every_pixel() {
    let device = &device();
    let want = displayed([CLEAR[0], CLEAR[1], CLEAR[2]]);
    for post_enabled in [true, false] {
        for exposure_ev in [0.0, 12.0] {
            let mut app = app(post_enabled, None);
            spawn_camera(&mut app, ClearMode::Color(CLEAR), exposure_ev);
            let pixels = render(device, &mut app);
            assert_eq!(pixels.len(), (WIDTH * HEIGHT * 4) as usize);
            let mut worst = (0, [0; 3], 0usize);
            for (index, px) in pixels.as_chunks::<4>().0.iter().enumerate() {
                let got = [i32::from(px[0]), i32::from(px[1]), i32::from(px[2])];
                let off = got
                    .iter()
                    .zip(&want)
                    .map(|(g, w)| (g - w).abs())
                    .max()
                    .unwrap_or(0);
                if off > worst.0 {
                    worst = (off, got, index);
                }
            }
            assert!(
                worst.0 <= 2,
                "post {post_enabled}, EV {exposure_ev}: pixel {} reads {:?}, want {want:?} at every pixel",
                worst.2,
                worst.1
            );
        }
    }
}

/// A material that shows the vertex color as is (white base color, no texture), lit or `unlit`.
fn vertex_color_material(unlit: bool) -> CpuMaterial {
    CpuMaterial {
        base_color: [1.0; 4],
        unlit,
        ..CpuMaterial::default()
    }
}

/// How a fog test frame is presented.
#[derive(Clone, Copy)]
enum Frame {
    /// Display-referred: post stack and temporal AA off, so the forward pass writes the displayed
    /// colors (temporal AA keeps a linear HDR frame for its history, like the post stack).
    Display,
    /// Linear HDR: the post stack and temporal AA on, the froxel volumetric fog and the physical
    /// atmosphere off. Both add their own in-scatter over every surface after the forward pass
    /// (the atmosphere's aerial perspective hazes a lit or `UnlitFog` quad at 500 m toward the
    /// sky blue), a separate effect from the forward fog under test; neither touches the solid
    /// clear.
    LinearHdr,
}

/// One fog test frame: a camera (EV 10) clearing with `clear`, dense linear fog (full by 100 m) of
/// color `FOG`, and the vertex-colored quad of half-size `half` at `distance` with `material`,
/// `UnlitFog` when `fogged`. Returns the frame's pixels.
fn fog_frame(
    device: &RenderDevice,
    frame: Frame,
    clear: ClearMode,
    (distance, half): (f32, f32),
    material: CpuMaterial,
    fogged: bool,
) -> Vec<u8> {
    let mut fog = FogSettings::linear(5.0, 100.0, FOG);
    fog.sky_inscatter = false;
    let mut app = app(matches!(frame, Frame::LinearHdr), Some(fog));
    {
        let mut settings = app.world_mut().resource_mut::<RenderSettings>();
        match frame {
            Frame::Display => settings.profile.anti_aliasing = AntiAliasing::None,
            Frame::LinearHdr => {
                settings.profile.anti_aliasing = AntiAliasing::Taa;
                settings.profile.volumetric_fog = false;
                settings.profile.physical_atmosphere = false;
            }
        }
    }
    spawn_camera(&mut app, clear, 10.0);
    let renderer = MeshRenderer::new(quad(half, distance), Arc::new(material));
    let entity = app.world_mut().spawn((Transform::default(), renderer)).id();
    if fogged {
        app.world_mut().entity_mut(entity).insert(UnlitFog);
    }
    render(device, &mut app)
}

/// The center pixel of a display-referred [`fog_frame`] with the sky behind and the quad filling
/// the view.
fn fog_scene(device: &RenderDevice, distance: f32, material: CpuMaterial, fogged: bool) -> [i32; 3] {
    center(&fog_frame(
        device,
        Frame::Display,
        ClearMode::Skybox,
        (distance, distance),
        material,
        fogged,
    ))
}

/// The vertex color as an unlit surface shows it.
fn vertex_unlit() -> [i32; 3] {
    unlit([VERTEX[0], VERTEX[1], VERTEX[2]])
}

/// An `UnlitFog` quad reads its vertex color at 1 m (as an unlit material does) and, at 500 m deep
/// in the fog, the fog color as the frame shows it on a lit surface.
#[test]
fn unlit_fog_quad_fades_into_fog() {
    let device = &device();
    let near = fog_scene(device, 1.0, vertex_color_material(false), true);
    assert_close("UnlitFog at 1 m", near, vertex_unlit(), 2);
    let far = fog_scene(device, 500.0, vertex_color_material(false), true);
    assert_close("UnlitFog at 500 m", far, displayed(FOG), 2);
}

/// A solid clear of the fog's color behind a small `UnlitFog` quad deep in the fog: the quad's
/// pixels and the background read the same color, in a display-referred and a linear HDR frame.
#[test]
fn unlit_fog_meets_a_fog_colored_clear() {
    let device = &device();
    let clear = ClearMode::Color([FOG[0], FOG[1], FOG[2], 1.0]);
    for (label, frame) in [("display", Frame::Display), ("linear HDR", Frame::LinearHdr)] {
        let pixels = fog_frame(
            device,
            frame,
            clear,
            (500.0, 50.0),
            vertex_color_material(false),
            true,
        );
        let corner = [i32::from(pixels[0]), i32::from(pixels[1]), i32::from(pixels[2])];
        assert_close(&format!("{label}: fog-colored clear"), corner, displayed(FOG), 2);
        assert_close(
            &format!("{label}: UnlitFog quad against the clear"),
            center(&pixels),
            corner,
            1,
        );
    }
    // The control: the same quad as a plain unlit material covers the center in its own color.
    let control = fog_frame(
        device,
        Frame::Display,
        clear,
        (500.0, 50.0),
        vertex_color_material(true),
        false,
    );
    assert_close("unlit quad over the clear", center(&control), vertex_unlit(), 2);
}

/// A plain unlit material keeps ignoring fog (the control: unchanged behavior).
#[test]
fn unlit_material_still_ignores_fog() {
    let device = &device();
    let far = fog_scene(device, 500.0, vertex_color_material(true), false);
    assert_close("unlit at 500 m", far, vertex_unlit(), 2);
}
