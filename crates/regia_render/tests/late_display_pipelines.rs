// SPDX-License-Identifier: MPL-2.0
//! After a level warm, switching post or gizmo settings creates no post or gizmo pipeline on
//! the frame thread (ADR-16325).
//!
//! A partner game's soak logged "post pipeline" (`Rgba16Float`) and "gizmo" creates on the
//! frame thread long after warm-up: each texture view and stereo eye got a post chain of its own
//! that compiled every post pipeline again on its first frame, a warm frame without post (a menu)
//! left the whole chain to the first stage frame, and the warm built only the gizmo styles its
//! frame drew. This warms a scene with post off and no gizmos, then draws frames with post on
//! (bloom, auto exposure), a texture view with its own chain, and gizmos of every line style,
//! joint shape and width mode, and counts this thread's frame-path creates
//! (`frame_path_counters`). Fixed frame counts, no wall clock.

use std::sync::Arc;

use regia_core::math::{Color, Mat4, Vec3};
use regia_render::gizmos::{
    DefaultGizmoConfigGroup, GizmoBatch, GizmoBuffer, GizmoConfig, GizmoFrame, GizmoLineConfig,
    GizmoLineJoint, GizmoLineStyle,
};
use regia_render::{
    DirectionalLightUniform, FramePathCounters, FramePathKind, FrameQuality, FrameRenderer, LabMaterial,
    LabMesh, LabScene, LabVertex, PostSettings, RenderDevice, RenderProfile, RenderProfilePreset,
    TextureViewSettings, frame_path_counters, take_frame_path_events, trace_frame_path,
};

// One device at a time (ADR-1439): held for the whole test, and declared first so the
// device drops while the lock is held.
static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

const W: u32 = 160;
const H: u32 = 90;

type Buffer = GizmoBuffer<DefaultGizmoConfigGroup>;

fn device() -> RenderDevice {
    match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no GPU adapter (install Mesa lavapipe or use WARP): {err}"),
    }
}

fn quad(corners: [[f32; 3]; 4], normal: [f32; 3], material: usize) -> LabMesh {
    LabMesh {
        vertices: corners
            .iter()
            .zip([[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]])
            .map(|(p, uv)| LabVertex::from_pos_normal_uv(*p, normal, uv))
            .collect(),
        indices: vec![0, 1, 2, 0, 2, 3],
        material,
        ..LabMesh::unskinned()
    }
}

/// Ground and a slab in front of the eye.
fn scene() -> LabScene {
    LabScene {
        width: W,
        height: H,
        eye: [0.0, 1.8, 0.0],
        target: [0.0, 1.0, -10.0],
        fov_y: 0.9,
        near: 0.1,
        far: 500.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: true,
        exposure_ev: 14.0,
        ambient_lux: 20_000.0,
        double_sided: false,
        post: None,
        directional: DirectionalLightUniform::new([0.3, -0.6, -0.4], [1.0, 0.95, 0.9], 100_000.0),
        local_lights: Vec::new(),
        materials: vec![LabMaterial {
            base_color: [0.5, 0.45, 0.4, 1.0],
            roughness: 0.8,
            ..LabMaterial::default()
        }],
        meshes: vec![
            quad(
                [
                    [-50.0, 0.0, 10.0],
                    [50.0, 0.0, 10.0],
                    [50.0, 0.0, -80.0],
                    [-50.0, 0.0, -80.0],
                ],
                [0.0, 1.0, 0.0],
                0,
            ),
            quad(
                [
                    [-2.0, 0.0, -9.0],
                    [2.0, 0.0, -9.0],
                    [2.0, 3.0, -9.0],
                    [-2.0, 3.0, -9.0],
                ],
                [0.0, 0.0, 1.0],
                0,
            ),
        ],
    }
}

fn quality() -> FrameQuality {
    FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::DesktopHigh))
}

/// A stage's post volume: bloom and auto exposure on, temporal AA off.
fn stage_post() -> PostSettings {
    PostSettings {
        bloom: true,
        auto_exposure: true,
        taa: false,
        ..PostSettings::default()
    }
}

/// One batch per line style, joint shape and width mode.
fn every_gizmo_style() -> GizmoFrame {
    let mut batches = Vec::new();
    let styles = [
        GizmoLineStyle::Solid,
        GizmoLineStyle::Dotted,
        GizmoLineStyle::Dashed {
            gap_scale: 3.0,
            line_scale: 5.0,
        },
    ];
    let joints = [
        GizmoLineJoint::Bevel,
        GizmoLineJoint::Miter,
        GizmoLineJoint::Round(6),
    ];
    for perspective in [false, true] {
        for (i, (style, joints)) in styles.into_iter().zip(joints).enumerate() {
            let x = i as f32 - 1.0;
            let mut strip = Buffer::new();
            strip.linestrip(
                [(0.0, 0.2), (0.3, 1.0), (0.6, 0.3)].map(|(dx, y)| Vec3::new(x + dx, y, -6.0)),
                Color::WHITE,
            );
            let config = GizmoConfig {
                line: GizmoLineConfig {
                    width: 6.0,
                    perspective,
                    style,
                    joints,
                    ..GizmoLineConfig::default()
                },
                ..GizmoConfig::default()
            };
            batches.push(GizmoBatch::from_view(strip.buffer(), Mat4::IDENTITY, &config));
        }
    }
    GizmoFrame {
        batches,
        ..GizmoFrame::default()
    }
}

/// Every post and gizmo pipeline the closure created on this thread, and all counters.
fn display_creates_during(run: impl FnOnce()) -> (FramePathCounters, Vec<String>, Vec<String>) {
    let before = frame_path_counters();
    trace_frame_path(true);
    run();
    let events = take_frame_path_events();
    trace_frame_path(false);
    let counters = frame_path_counters().since(before);
    let all: Vec<String> = events
        .iter()
        .filter(|e| e.kind != FramePathKind::BlockingPoll)
        .map(|e| format!("{:?} {:?}", e.kind, e.label))
        .collect();
    let display = all
        .iter()
        .filter(|label| label.contains("post pipeline") || label.contains("\"gizmo\""))
        .cloned()
        .collect();
    (counters, all, display)
}

#[test]
fn post_texture_views_and_gizmos_after_a_menu_warm_create_no_display_pipeline() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let mut renderer = FrameRenderer::new();
    let lab = scene();
    // The menu's warm: post off, no gizmos.
    let frame = lab.as_frame_scene_with_quality(quality());
    renderer.prewarm(&device, &frame.meshes, 64).expect("prewarm");
    renderer
        .warm_scene(&device, &frame, wgpu::TextureFormat::Rgba8UnormSrgb, true)
        .expect("warm scene");
    renderer.render_offscreen(&device, &frame).expect("menu frame");

    let post = stage_post();
    let (counters, all, display) = display_creates_during(|| {
        // The stage: its post volume turns post on.
        let mut stage = lab.as_frame_scene_with_quality(quality());
        stage.post = Some(&post);
        for _ in 0..3 {
            renderer.render_offscreen(&device, &stage).expect("stage frame");
        }
        // A render-to-texture camera's first frames: a post chain of its own.
        for _ in 0..2 {
            let mut view = lab.as_frame_scene_with_quality(quality());
            view.post = Some(&post);
            renderer
                .render_texture_view(&device, 7, view, &TextureViewSettings::default())
                .expect("texture view");
        }
        // Debug lines switched on mid-stage.
        renderer.set_gizmos(Some(Arc::new(every_gizmo_style())));
        for _ in 0..2 {
            renderer.render_offscreen(&device, &stage).expect("gizmo frame");
        }
    });
    println!("after the warm: {counters:?}\n{all:#?}");
    assert!(
        display.is_empty(),
        "post or gizmo pipelines created on the frame thread after the warm: {display:#?}"
    );
}

/// A second texture view after the first: its fresh post chain finds the renderer's shared
/// post objects, so it compiles nothing.
#[test]
fn a_second_texture_view_reuses_the_first_views_post_pipelines() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let mut renderer = FrameRenderer::new();
    let lab = scene();
    let post = stage_post();
    let mut frame = lab.as_frame_scene_with_quality(quality());
    frame.post = Some(&post);
    renderer.render_offscreen(&device, &frame).expect("first frame");
    let settings = TextureViewSettings::default();
    for _ in 0..2 {
        let mut view = lab.as_frame_scene_with_quality(quality());
        view.post = Some(&post);
        renderer
            .render_texture_view(&device, 1, view, &settings)
            .expect("first texture view");
    }
    let (_, all, display) = display_creates_during(|| {
        for _ in 0..2 {
            let mut view = lab.as_frame_scene_with_quality(quality());
            view.post = Some(&post);
            renderer
                .render_texture_view(&device, 2, view, &settings)
                .expect("second texture view");
        }
    });
    println!("second view: {all:#?}");
    assert!(
        display.is_empty(),
        "the second texture view compiled post pipelines again: {display:#?}"
    );
}
