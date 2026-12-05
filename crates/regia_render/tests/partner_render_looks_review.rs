// SPDX-License-Identifier: MPL-2.0
//! Regression proofs for ADR-10908.

use regia_core::glam::Mat4;
use regia_render::{
    ALPHA_BLEND, DirectionalLightUniform, FogSettings, FrameMesh, FrameQuality, FrameRenderer, FrameScene,
    LabMaterial, LabVertex, PostSettings, RenderDevice,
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

#[test]
fn review_sky_layer_preserves_a_blended_thin_film() {
    sky_layer_preserves_film(ALPHA_BLEND);
}

#[test]
fn sky_layer_preserves_premultiplied_and_additive_thin_film() {
    sky_layer_preserves_film(regia_render::ALPHA_PREMULTIPLIED);
    sky_layer_preserves_film(regia_render::ALPHA_ADDITIVE);
}

fn sky_layer_preserves_film(alpha_mode: u32) {
    let device = regia_test_utils::serial_gpu::serial_device().expect("lavapipe device");
    let plain = LabMaterial {
        base_color: [0.02, 0.02, 0.03, 0.5],
        roughness: 0.25,
        alpha_mode,
        ..LabMaterial::default()
    };
    let filmed = LabMaterial {
        thin_film: regia_render::ThinFilmFactors {
            factor: 1.0,
            ior: 1.33,
            thickness_min: 100.0,
            thickness_max: 380.0,
        },
        ..plain.clone()
    };
    let look = Look {
        sun_lux: 3.0,
        ..Look::default()
    };
    let draw = |material: &LabMaterial| {
        render(
            &mut FrameRenderer::new(),
            &device,
            &[Item {
                key: 1,
                material,
                at: [0.0; 3],
            }],
            &look,
        )
    };
    let regular_plain = draw(&plain);
    let regular_film = draw(&filmed);
    assert_ne!(
        regular_plain, regular_film,
        "control: thin film changes the ordinary blended surface"
    );
    let sky_film = draw(&LabMaterial {
        sky_layer: true,
        ..filmed
    });
    // No opaque occluder: moving the same draw into the sky layer changes only depth/order.
    assert!(
        sky_film == regular_film,
        "the sky layer must preserve the material's thin-film response ({} differing bytes)",
        sky_film.iter().zip(&regular_film).filter(|(a, b)| a != b).count()
    );
}

#[test]
fn review_changing_sky_layer_invalidates_the_static_screen() {
    let device = regia_test_utils::serial_gpu::serial_device().expect("lavapipe device");
    let ground = LabMaterial {
        base_color: [1.0, 0.0, 0.0, 1.0],
        unlit: true,
        ..LabMaterial::default()
    };
    let sheet = LabMaterial {
        base_color: [0.0, 1.0, 0.0, 1.0],
        unlit: true,
        alpha_mode: ALPHA_BLEND,
        ..LabMaterial::default()
    };
    let sky = LabMaterial {
        sky_layer: true,
        ..sheet.clone()
    };
    let vertices = quad();
    let look = Look {
        post: Some(PostSettings::golden_deterministic()),
        ..Look::default()
    };
    let draw = |renderer: &mut FrameRenderer, material: &LabMaterial| {
        let items = [
            Item {
                key: 1,
                material: &ground,
                at: [-2.0, 0.0, 0.0],
            },
            Item {
                key: 2,
                material,
                at: [0.0, 1.0, 0.0],
            },
        ];
        let mut frame = scene(&items, &vertices, &look);
        frame.depth_prepass = true;
        frame.quality.screen_space_gi = true;
        frame.quality.paged_sun_shadows = true;
        assert!(frame.quality.reuse_static_screen());
        renderer.render_offscreen(&device, &frame).expect("frame").pixels
    };
    let mut renderer = FrameRenderer::new();
    let before = draw(&mut renderer, &sheet);
    let held = draw(&mut renderer, &sheet);
    assert!(
        renderer.screen_pass_report().screen_cache_hit,
        "control: a held view uses the screen cache"
    );
    assert_eq!(before, held);
    let expected = draw(&mut FrameRenderer::new(), &sky);
    assert_ne!(expected, before, "control: opaque ground covers a sky layer");
    let actual = draw(&mut renderer, &sky);
    assert!(
        actual == expected,
        "changing sky_layer under a stable material key must invalidate the held composite ({} differing bytes, cache hit {})",
        actual.iter().zip(&expected).filter(|(a, b)| a != b).count(),
        renderer.screen_pass_report().screen_cache_hit
    );
}

#[test]
fn review_emissive_lite_materials_still_show_the_normal_debug_view() {
    emissive_lite_normal_view(regia_render::forward_lite::ForwardLite::Low);
}

#[test]
fn emissive_lite_high_materials_still_show_the_normal_debug_view() {
    emissive_lite_normal_view(regia_render::forward_lite::ForwardLite::High);
}

fn emissive_lite_normal_view(tier: regia_render::forward_lite::ForwardLite) {
    use regia_render::shading_model::MaterialShading;
    use regia_render::{DebugViewMode, LightsViews};

    let device = regia_test_utils::serial_gpu::serial_device().expect("headless device");
    let material = LabMaterial {
        emissive: [0.6, 0.0, 0.0],
        emissive_intensity: 1.0,
        ..LabMaterial::default()
    };
    let vertices = quad();
    let items = [Item {
        key: 1,
        material: &material,
        at: [0.0; 3],
    }];
    let look = Look::default();
    let draw = |emissive: bool, mode: DebugViewMode| {
        let mut renderer = FrameRenderer::new();
        renderer.set_forward_lite(Some(tier));
        renderer.set_lights_views(&LightsViews {
            shading_view: mode,
            ..LightsViews::default()
        });
        if emissive {
            renderer.set_material_shading([(1, MaterialShading::emissive())]);
        }
        let frame = scene(&items, &vertices, &look);
        renderer.render_offscreen(&device, &frame).expect("frame").pixels
    };
    let expected = draw(false, DebugViewMode::Normals);
    let glow = draw(true, DebugViewMode::Lit);
    assert_ne!(
        expected, glow,
        "control: normal colors differ from the red emission"
    );
    let actual = draw(true, DebugViewMode::Normals);
    assert!(
        actual == expected,
        "the lite emissive branch must honor the normal view ({} differing bytes; still the lit emission: {})",
        actual.iter().zip(&expected).filter(|(a, b)| a != b).count(),
        actual == glow
    );
}

#[test]
fn taking_an_empty_capture_cancels_a_request_without_a_post_stack() {
    let device = regia_test_utils::serial_gpu::serial_device().expect("headless device");
    let mut renderer = FrameRenderer::new();
    let vertices = quad();
    let no_post = Look::default();
    renderer.request_hdr_capture();
    renderer
        .render_offscreen(&device, &scene(&[], &vertices, &no_post))
        .expect("frame without post");
    assert!(
        renderer
            .take_hdr_capture(&device)
            .expect("empty capture")
            .is_none()
    );
    let post = Look {
        post: Some(PostSettings::golden_deterministic()),
        ..Look::default()
    };
    let post_frame = scene(&[], &vertices, &post);
    renderer
        .render_offscreen(&device, &post_frame)
        .expect("post frame");
    assert!(
        renderer
            .take_hdr_capture(&device)
            .expect("unrequested capture")
            .is_none(),
        "taking an empty capture must cancel the request before a later post frame"
    );
    renderer.request_hdr_capture();
    renderer
        .render_offscreen(&device, &post_frame)
        .expect("requested post frame");
    assert!(
        renderer
            .take_hdr_capture(&device)
            .expect("requested capture")
            .is_some(),
        "control: requesting again still captures the next post frame"
    );
}
