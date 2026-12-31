// SPDX-License-Identifier: MPL-2.0
//! Object wetness (spec 99 § 18.6): an entity with an `ObjectWetness` draws darker and smoother
//! than a dry one, on the full and on both lite forward paths, and is back to the dry picture,
//! byte for byte, once it has dried.
//!
//! The wall under test faces the camera with the sun behind it, so the mirror direction is the
//! center of the picture: a lower roughness gathers the sun's reflection there, and the corners
//! show the albedo. The ECS path extracts the frame; the images need a headless device (lavapipe).

use std::sync::Arc;

use regia_app::prelude::*;
use regia_render::forward_lite::ForwardLite;
use regia_render::{
    Camera, CpuMaterial, CpuMesh, DirectionalLight, ExtractedFrame, FrameRenderer, LabVertex, LodViewport,
    MeshRenderer, RenderDevice, RenderProfilePreset, RenderSettings, ViewVisibilityStats, extract_frame,
    extract_object_wetness, update_view_visibility,
};
use regia_scene::Transform;
use regia_scene::propagate::propagate_transforms;
use regia_scene::weather::ObjectWetness;

const WIDTH: u32 = 96;
const HEIGHT: u32 = 64;
const HALF_LIFE_S: f32 = 4.5;

fn device() -> RenderDevice {
    match RenderDevice::shared_headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    }
}

/// A rough gray wall that fills the view.
fn wall() -> Arc<CpuMesh> {
    let vertices = [[-6.0, -6.0], [6.0, -6.0], [6.0, 6.0], [-6.0, 6.0]]
        .into_iter()
        .map(|[x, y]| LabVertex::from_pos_normal_uv([x, y, -3.0], [0.0, 0.0, 1.0], [0.0, 0.0]))
        .collect();
    Arc::new(CpuMesh {
        vertices,
        indices: vec![0, 1, 2, 0, 2, 3],
    })
}

/// The first frame of the wall on a new renderer: its RGBA8 pixels, and how many wet instances the
/// renderer was given. `wet` is the wall's `ObjectWetness`, `None` for an entity without one.
fn render(device: &RenderDevice, lite: Option<ForwardLite>, wet: Option<ObjectWetness>) -> (Vec<u8>, usize) {
    let mut app = App::new();
    app.init_resource::<ExtractedFrame>();
    app.init_resource::<ViewVisibilityStats>();
    let mut settings = RenderSettings::from_profile(RenderProfilePreset::DesktopHigh);
    settings.post.bloom = false;
    settings.post.vignette = 0.0;
    settings.post.film_grain = 0.0;
    app.insert_resource(settings);
    app.insert_resource(LodViewport {
        width: WIDTH,
        height: HEIGHT,
    });
    app.add_systems(PostUpdate, propagate_transforms);
    app.add_systems(
        Render,
        (extract_frame, extract_object_wetness, update_view_visibility).chain(),
    );
    app.world_mut().spawn((
        Transform::default(),
        Camera {
            exposure_ev: Some(13.0),
            ..Camera::default()
        },
    ));
    app.world_mut().spawn(DirectionalLight {
        direction: [0.0, 0.0, -1.0],
        color: [1.0; 3],
        illuminance: 20_000.0,
        cast_shadows: false,
        static_shadow: false,
    });
    let mut entity = app.world_mut().spawn((
        Transform::default(),
        MeshRenderer::new(
            wall(),
            Arc::new(CpuMaterial {
                base_color: [0.5, 0.5, 0.5, 1.0],
                roughness: 0.8,
                metallic: 0.0,
                ..CpuMaterial::default()
            }),
        ),
    ));
    if let Some(wet) = wet {
        entity.insert(wet);
    }
    app.update();

    let extracted = app.world().resource::<ExtractedFrame>();
    let scene = extracted.frame_scene(0, WIDTH, HEIGHT);
    let mut renderer = FrameRenderer::new();
    renderer.set_forward_lite(lite);
    renderer.set_object_wetness(&extracted.object_wetness);
    let pixels = renderer.render_offscreen(device, &scene).expect("frame").pixels;
    (pixels, renderer.object_wetness_count())
}

/// Mean green of the 8×8 block whose top left pixel is (`x`, `y`).
fn block(pixels: &[u8], x: u32, y: u32) -> f32 {
    let mut sum = 0;
    for row in y..y + 8 {
        for column in x..x + 8 {
            sum += u32::from(pixels[((row * WIDTH + column) * 4 + 1) as usize]);
        }
    }
    sum as f32 / 64.0
}

/// The wall's corner (albedo) and center (albedo plus the sun's reflection).
fn corner_and_center(pixels: &[u8]) -> (f32, f32) {
    (block(pixels, 2, 2), block(pixels, WIDTH / 2 - 4, HEIGHT / 2 - 4))
}

/// `wet` after `half_lives` half-lives out of the water, in 60 Hz steps.
fn dried(mut wet: ObjectWetness, half_lives: f32) -> ObjectWetness {
    let steps = (half_lives * HALF_LIFE_S * 60.0).round() as u32;
    for _ in 0..steps {
        wet = wet.step(0.0, HALF_LIFE_S, 1.0 / 60.0);
    }
    wet
}

#[test]
fn a_wet_object_reads_darker_and_smoother_and_dries_back_to_the_dry_picture() {
    let device = &device();
    for lite in [None, Some(ForwardLite::Low), Some(ForwardLite::High)] {
        let (plain, wet_instances) = render(device, lite, None);
        assert_eq!(wet_instances, 0);
        let (dry, wet_instances) = render(device, lite, Some(ObjectWetness(0.0)));
        assert_eq!(wet_instances, 0, "{lite:?}: a dry object is not a wet instance");
        assert!(
            dry == plain,
            "{lite:?}: a dry object draws as one that was never wet"
        );

        let soaked = ObjectWetness(0.0).step(1.0, HALF_LIFE_S, 1.0 / 60.0);
        let (wet, wet_instances) = render(device, lite, Some(soaked));
        assert_eq!(wet_instances, 1);
        let (half, _) = render(device, lite, Some(dried(soaked, 1.0)));

        let (dry_corner, dry_center) = corner_and_center(&dry);
        let (wet_corner, wet_center) = corner_and_center(&wet);
        let (half_corner, _) = corner_and_center(&half);
        let seen = format!(
            "{lite:?}: corner dry {dry_corner} half {half_corner} wet {wet_corner}, center dry {dry_center} wet {wet_center}"
        );
        assert!(dry_corner > 30.0 && dry_center < 250.0, "exposed, {seen}");
        assert!(wet_corner < dry_corner - 8.0, "darker, {seen}");
        assert!(
            half_corner < dry_corner - 2.0 && half_corner > wet_corner + 2.0,
            "half dry lies between, {seen}"
        );
        assert!(
            wet_center / wet_corner > dry_center / dry_corner * 1.05,
            "smoother, {seen}"
        );

        // Go past six half-lives so the value falls strictly below 1/64.
        let gone = dried(soaked, 6.1);
        assert_eq!(gone, ObjectWetness(0.0));
        let (back, _) = render(device, lite, Some(gone));
        assert!(back == dry, "{lite:?}: dried off, the picture is the dry one");
    }
}
