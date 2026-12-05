// SPDX-License-Identifier: MPL-2.0
//! The boot tier's warm list covers the first scene of a game running Android's default profile
//! (ADR-10120, KI-RB-004): a lit mesh with the default material, the sun with shadows, a camera,
//! extracted by the engine's own extract system under Mobile High settings. The boot warm
//! (`pipeline_warm::boot_warm_frame` in a `frame_job_handoff`, as `start_pipeline_warm` queues it)
//! runs on a warm worker, the runtime renderer adopts it, and the first scene's frames then create
//! no pipeline on the frame thread.
//!
//! The lite forward tier a phone draws with is forced (`forward_lite::set_recorded_env`): the
//! reference rasterizer does not take it on its own. Its own test binary: the counters are per
//! thread and the forward-lite override is per process.

use std::sync::Arc;

use regia_app::prelude::*;
use regia_core::glam::{Affine3A, Vec3};
use regia_render::forward_lite::ForwardLite;

use regia_render::pipeline_warm::{boot_warm_frame, frame_job_handoff};
use regia_render::{
    CpuMaterial, CpuMesh, ExtractedFrame, FrameRenderer, LabVertex, PipelineWarmQueue, RenderDevice,
    RenderProfilePreset, RenderSettings, WarmTier,
};

/// The first scene as the extract system produces it under `settings`: a camera, a lit quad with
/// the default material and the sun with shadows.
fn first_scene(settings: &RenderSettings) -> ExtractedFrame {
    let mut app = App::new();
    app.init_resource::<ExtractedFrame>();
    app.insert_resource(settings.clone());
    app.add_systems(Render, regia_render::runtime::extract_frame);
    let view =
        regia_core::glam::camera::rh::view::look_at_mat4(Vec3::new(0.0, 3.0, 4.0), Vec3::ZERO, Vec3::Y);
    let camera = regia_scene::Transform::from_affine(Affine3A::from_mat4(view.inverse()));
    app.world_mut().spawn((
        camera,
        regia_scene::GlobalTransform(camera.compute_affine()),
        regia_render::Camera::default(),
    ));
    let corners = [
        [-1.0, 0.0, -1.0],
        [1.0, 0.0, -1.0],
        [1.0, 0.0, 1.0],
        [-1.0, 0.0, 1.0],
    ];
    let uvs = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];
    let mesh = Arc::new(CpuMesh {
        vertices: corners
            .into_iter()
            .zip(uvs)
            .map(|(p, uv)| LabVertex::from_pos_normal_uv(p, [0.0, 1.0, 0.0], uv))
            .collect(),
        indices: vec![0, 2, 1, 0, 3, 2],
    });
    let quad = regia_scene::Transform::default();
    app.world_mut().spawn((
        quad,
        regia_scene::GlobalTransform(quad.compute_affine()),
        regia_render::MeshRenderer::new(mesh, Arc::new(CpuMaterial::default())),
    ));
    app.world_mut().spawn(regia_render::DirectionalLight {
        direction: [0.3, -0.9, 0.2],
        color: [1.0; 3],
        illuminance: 100_000.0,
        cast_shadows: true,
        static_shadow: false,
    });
    app.update();
    let frame = app.world().resource::<ExtractedFrame>().clone();
    assert!(
        frame.is_renderable(),
        "the first scene extracts a camera and a mesh"
    );
    frame
}

#[test]
fn android_first_scene_warm_list_is_complete() {
    let device = match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => {
            eprintln!("skip android_first_scene_warm_list_is_complete: no adapter ({err})");
            return;
        }
    };
    // The phone's forward tier (after the device recorded its own adapter answer).
    let _ = regia_render::forward_lite::set_recorded_env(Some(ForwardLite::High));
    let settings = RenderSettings::from_profile(RenderProfilePreset::MobileHigh);
    let format = wgpu::TextureFormat::Rgba8Unorm;

    let queue = PipelineWarmQueue::new(1);
    queue.push(
        WarmTier::Boot,
        "canonical frame",
        frame_job_handoff(boot_warm_frame(&settings, None), format, queue.clone()),
    );
    queue.start(&device);
    assert!(
        queue.wait_tier(WarmTier::Boot, std::time::Duration::from_secs(600)),
        "boot tier did not finish"
    );
    let mut warmed = queue.take_warmed_renderer().expect("handoff renderer");
    queue.shutdown();
    let mut runtime = FrameRenderer::new();
    assert!(
        runtime.adopt_warm_pipelines(&mut warmed),
        "a fresh renderer adopts"
    );

    let frame = first_scene(&settings);
    let (view_index, _) = frame.window_views()[0];
    let before = regia_render::pipeline_cache::pipelines_created_on_this_thread();
    regia_render::log_pipeline_creates(true);
    for n in 0..3 {
        let scene = frame.frame_scene(view_index, 160, 96);
        runtime
            .render_offscreen(&device, &scene)
            .unwrap_or_else(|err| panic!("first scene frame {n}: {err}"));
    }
    let created = regia_render::pipeline_cache::pipelines_created_on_this_thread() - before;
    let missing: Vec<String> = regia_render::take_pipeline_creates()
        .into_iter()
        .filter(|(_, detail)| !detail.warm_worker)
        .map(|(label, detail)| match detail.site {
            Some(site) => format!("{label} ({}:{})", site.file(), site.line()),
            None => label,
        })
        .collect();
    regia_render::log_pipeline_creates(false);
    let _ = regia_render::forward_lite::set_recorded_env(None);
    assert_eq!(
        created, 0,
        "the first scene created {created} pipeline(s) on the frame thread after the boot warm: {missing:?}"
    );
}
