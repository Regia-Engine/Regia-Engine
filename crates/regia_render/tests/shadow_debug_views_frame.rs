// SPDX-License-Identifier: MPL-2.0
//! The shadow debug views (ADR-10977) in a real frame, on lavapipe: each draws something other
//! than the lit frame, and switching one on and back off leaves the lit frame byte-identical to a
//! renderer that never switched (compared at the same frame index). No golden image: the checks
//! compare readbacks of two renderers.

use regia_render::{
    DebugViewMode, DirectionalLightUniform, FrameQuality, FrameRenderer, LabMaterial, LabMesh, LabScene,
    LabVertex, LightsViews, PostSettings, RenderDevice,
};

const W: u32 = 128;
const H: u32 = 96;

/// The shadow views (`shading_view_code` 11-15).
const SHADOW_VIEWS: [DebugViewMode; 5] = [
    DebugViewMode::ShadowTexelDensity,
    DebugViewMode::ShadowCascadeSeams,
    DebugViewMode::ShadowBiasCheck,
    DebugViewMode::ShadowPages,
    DebugViewMode::ShadowDepth,
];

fn device() -> RenderDevice {
    match RenderDevice::shared_headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    }
}

/// A quad in the XY plane centred on `(cx, cy)` at depth `z`, front face +Z.
fn quad(cx: f32, cy: f32, z: f32, half_w: f32, half_h: f32) -> LabMesh {
    let corners = [
        ([cx - half_w, cy - half_h, z], [0.0, 1.0]),
        ([cx + half_w, cy - half_h, z], [1.0, 1.0]),
        ([cx + half_w, cy + half_h, z], [1.0, 0.0]),
        ([cx - half_w, cy + half_h, z], [0.0, 0.0]),
    ];
    LabMesh {
        vertices: corners
            .iter()
            .map(|&(position, uv)| LabVertex::from_pos_normal_uv(position, [0.0, 0.0, 1.0], uv))
            .collect(),
        indices: vec![0, 1, 2, 0, 2, 3],
        ..LabMesh::unskinned()
    }
}

/// A wall quad with a small caster in front of it, lit by a shadowed sun; ambient 0, no IBL.
fn scene() -> LabScene {
    LabScene {
        width: W,
        height: H,
        eye: [0.0, 0.0, 3.0],
        target: [0.0, 0.0, 0.0],
        fov_y: 0.9,
        near: 0.05,
        far: 100.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: false,
        exposure_ev: 12.0,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(PostSettings {
            exposure_ev: 12.0,
            ..PostSettings::golden_deterministic()
        }),
        directional: DirectionalLightUniform::new([-0.3, -0.2, -1.0], [1.0, 1.0, 1.0], 30_000.0),
        local_lights: Vec::new(),
        materials: vec![LabMaterial {
            base_color: [0.7, 0.45, 0.3, 1.0],
            roughness: 0.9,
            metallic: 0.0,
            ..LabMaterial::default()
        }],
        meshes: vec![quad(0.0, 0.0, 0.0, 2.0, 1.5), quad(0.3, 0.2, 0.6, 0.3, 0.3)],
    }
}

fn views(mode: DebugViewMode) -> LightsViews {
    LightsViews {
        shading_view: mode,
        ..LightsViews::default()
    }
}

fn renderer(frame: &regia_render::FrameScene<'_>) -> FrameRenderer {
    let mut renderer = FrameRenderer::new();
    if frame.quality.visibility_buffer {
        for mesh in &frame.meshes {
            let positions: Vec<_> = mesh.vertices.iter().map(|vertex| vertex.position).collect();
            let meshlets = regia_asset_pipeline::build_meshlet_mesh(
                &positions,
                mesh.indices,
                &regia_asset_pipeline::MeshletSettings::default(),
            )
            .expect("fixture meshlets");
            renderer.insert_meshlets(mesh.mesh_key, std::sync::Arc::new(meshlets));
        }
    }
    renderer
}

/// Mean absolute difference of the colour channels over the centre half of the view.
fn mean_abs_diff(a: &[u8], b: &[u8]) -> f64 {
    let (mut sum, mut n) = (0.0, 0.0);
    for y in H / 4..3 * H / 4 {
        for x in W / 4..3 * W / 4 {
            let i = ((y * W + x) * 4) as usize;
            for c in 0..3 {
                sum += (f64::from(a[i + c]) - f64::from(b[i + c])).abs();
                n += 1.0;
            }
        }
    }
    sum / n
}

#[test]
fn shadow_debug_views_off_identical() {
    check_shadow_views(false);
}

#[test]
fn shadow_debug_views_off_identical_on_visibility_buffer() {
    check_shadow_views(true);
}

fn check_shadow_views(visibility_buffer: bool) {
    let device = device();
    let scene = scene();
    let frame = scene.as_frame_scene_with_quality(FrameQuality {
        visibility_buffer,
        ..FrameQuality::LAB
    });
    // The control never leaves Lit; it renders as many frames as the switched renderer.
    let mut control = renderer(&frame);
    control
        .render_offscreen(&device, &frame)
        .expect("control frame 0");
    let lit = control
        .render_offscreen(&device, &frame)
        .expect("control frame 1")
        .pixels;
    if visibility_buffer {
        assert!(
            control.visbuffer_stats().frames > 0,
            "the visibility-buffer test must exercise the resolve path"
        );
    }
    for mode in SHADOW_VIEWS {
        let mut switched = renderer(&frame);
        switched.set_lights_views(&views(mode));
        let view = switched
            .render_offscreen(&device, &frame)
            .expect("view frame")
            .pixels;
        if visibility_buffer {
            assert!(
                switched.visbuffer_stats().frames > 0,
                "{mode:?} must exercise the resolve path"
            );
        }
        switched.set_lights_views(&LightsViews::default());
        let back = switched
            .render_offscreen(&device, &frame)
            .expect("lit again")
            .pixels;
        let diff = mean_abs_diff(&view, &lit);
        eprintln!("{mode:?}: mean diff from lit {diff:.2}");
        assert!(
            diff > 3.0,
            "{mode:?} must draw something other than lit: {diff:.2}"
        );
        assert!(
            back == lit,
            "{mode:?} switched off must give the never-switched lit frame"
        );
    }
}

/// A wall quad whose triangles face +Z (toward the camera and the sun) while its vertex normals
/// lean away from the sun, so the shading normal and the rasterised-triangle normal disagree on
/// which side the sun is.
fn tilted_normal_scene() -> LabScene {
    let mut scene = scene();
    // l = -direction = (1, 0, 0.5): the face (+Z) sees the sun, the shading normal does not.
    scene.directional = DirectionalLightUniform::new([-1.0, 0.0, -0.5], [1.0, 1.0, 1.0], 30_000.0);
    let mut wall = quad(0.0, 0.0, 0.0, 2.0, 1.5);
    for vertex in &mut wall.vertices {
        *vertex = LabVertex::from_pos_normal_uv(vertex.position, [-0.6, 0.0, 0.8], vertex.uv);
    }
    scene.meshes = vec![wall];
    scene
}

/// Pixels in the centre half painted the bias check's leak red.
fn leak_red_pixels(pixels: &[u8]) -> usize {
    let mut count = 0;
    for y in H / 4..3 * H / 4 {
        for x in W / 4..3 * W / 4 {
            let i = ((y * W + x) * 4) as usize;
            let (r, g, b) = (
                f32::from(pixels[i]),
                f32::from(pixels[i + 1]),
                f32::from(pixels[i + 2]),
            );
            if r > 100.0 && r > 1.5 * g && r > 1.5 * b {
                count += 1;
            }
        }
    }
    count
}

#[test]
fn shadow_bias_check_uses_the_triangle_normal() {
    check_bias_check_triangle_normal(false);
}

#[test]
fn shadow_bias_check_uses_the_triangle_normal_on_visibility_buffer() {
    check_bias_check_triangle_normal(true);
}

/// The cascade compare takes the rasterised triangle's normal, so the bias check must too: a
/// texel whose triangle faces the sun is not a leak even when its shading normal faces away.
fn check_bias_check_triangle_normal(visibility_buffer: bool) {
    let device = device();
    let scene = tilted_normal_scene();
    let frame = scene.as_frame_scene_with_quality(FrameQuality {
        visibility_buffer,
        ..FrameQuality::LAB
    });
    let mut renderer = renderer(&frame);
    renderer.set_lights_views(&views(DebugViewMode::ShadowBiasCheck));
    renderer.render_offscreen(&device, &frame).expect("view frame 0");
    let view = renderer
        .render_offscreen(&device, &frame)
        .expect("view frame 1")
        .pixels;
    if visibility_buffer {
        assert!(
            renderer.visbuffer_stats().frames > 0,
            "the visibility-buffer test must exercise the resolve path"
        );
    }
    let red = leak_red_pixels(&view);
    let centre = (W / 2 * H / 2) as usize;
    eprintln!("bias check leak pixels: {red} of {centre}");
    assert_eq!(
        red, 0,
        "a sun-facing triangle with a shading normal turned away is painted as a leak"
    );
}
