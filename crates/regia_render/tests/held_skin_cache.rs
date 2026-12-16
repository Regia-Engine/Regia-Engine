// SPDX-License-Identifier: MPL-2.0
//! Palette content invalidates held AO, SSGI, SSR and the temporal resolve.

#[path = "held_skin_cache/fixture.rs"]
mod fixture;

use fixture::*;
use regia_render::{FrameRenderer, JointMatrix, RenderDevice};

static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn held_skin_cache_tracks_content_and_draw_assignment() {
    let _guard = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = RenderDevice::headless().expect("headless GPU");
    eprintln!("adapter: {:?}", device.adapter.get_info());
    for taa in [false, true] {
        let mut scene = fixture(false);
        let mut renderer = FrameRenderer::new();
        let before = hold(&mut renderer, &device, &scene, taa);
        capture(&format!("held-taa-{taa}"), &scene, &before);
        let held = renderer.screen_pass_report();
        if taa {
            assert_eq!(held, regia_render::ScreenPassReport::default());
        } else {
            assert!(held.screen_cache_hit, "fixture must reach composite reuse");
        }
        assert!(!held.ssao && !held.ssgi_gather && !held.ssr, "held: {held:?}");
        assert_eq!(before, render(&mut renderer, &device, &scene, taa, true));

        let copy = scene.meshes[0].joints.clone();
        assert_ne!(copy.as_ptr(), scene.meshes[0].joints.as_ptr());
        scene.meshes[0].joints = copy;
        assert_eq!(before, render(&mut renderer, &device, &scene, taa, true));
        assert!(!renderer.screen_pass_report().ssao, "allocation is not content");

        // Fixed keyframes of an in-place clip; the root and every draw key stay fixed.
        let address = scene.meshes[0].joints.as_ptr();
        let mut previous = before;
        for dy in [0.5, -0.25, 0.0] {
            scene.meshes[0].joints[1] = JointMatrix::translation(0.0, dy, 0.0);
            assert_eq!(address, scene.meshes[0].joints.as_ptr());
            let changed = render(&mut renderer, &device, &scene, taa, true);
            assert_passes_refresh(&renderer);
            assert_posed_region_changed(&previous, &changed, &scene);
            capture(&format!("pose-{dy}-taa-{taa}"), &scene, &changed);
            previous = hold(&mut renderer, &device, &scene, taa);
        }

        scene.meshes[1].joints[0] = JointMatrix::translation(0.0, 0.4, 0.0);
        render(&mut renderer, &device, &scene, taa, true);
        assert_passes_refresh(&renderer);
        hold(&mut renderer, &device, &scene, taa);
        scene.meshes[1].joints.swap(0, 1);
        render(&mut renderer, &device, &scene, taa, true);
        assert_passes_refresh(&renderer);
        hold(&mut renderer, &device, &scene, taa);
        let (a, b) = scene.meshes.split_at_mut(1);
        std::mem::swap(&mut a[0].joints, &mut b[0].joints);
        render(&mut renderer, &device, &scene, taa, true);
        assert_passes_refresh(&renderer);

        // Empty palettes retain rigid-frame reuse; adding/removing one is content.
        for mesh in &mut scene.meshes {
            mesh.joints.clear();
        }
        render(&mut renderer, &device, &scene, taa, true);
        assert_passes_refresh(&renderer);
        let rigid = hold(&mut renderer, &device, &scene, taa);
        assert_eq!(rigid, render(&mut renderer, &device, &scene, taa, true));
        assert!(!renderer.screen_pass_report().ssao);
        scene.meshes[0].joints = vec![JointMatrix::identity(); 2];
        render(&mut renderer, &device, &scene, taa, true);
        assert_passes_refresh(&renderer);
    }
}

#[test]
fn held_skin_cache_folding_and_reuse_off() {
    let _guard = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = RenderDevice::headless().expect("headless GPU");
    for fold in [false, true] {
        let mut scene = fixture(true);
        let mut renderer = FrameRenderer::new();
        renderer.set_rigid_skin_fold(fold);
        let before = hold(&mut renderer, &device, &scene, false);
        assert!(renderer.screen_pass_report().screen_cache_hit);
        assert_eq!(renderer.draw_stats().rigid_skin_folded, if fold { 2 } else { 0 });
        scene.meshes[0].joints[0] = JointMatrix::translation(0.0, 0.5, 0.0);
        let changed = render(&mut renderer, &device, &scene, false, true);
        assert_passes_refresh(&renderer);
        assert_ne!(before, changed);
        let off = render(&mut renderer, &device, &scene, false, false);
        assert_passes_refresh(&renderer);
        assert_eq!(changed, off, "cache off must draw the same pose");
    }
}

#[test]
fn held_skin_cache_preserves_morph_invalidation() {
    use regia_render::{MorphInstance, MorphMode, MorphTargets};
    use std::sync::Arc;
    let _guard = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = RenderDevice::headless().expect("headless GPU");
    let mut scene = fixture(false);
    for mesh in &mut scene.meshes {
        mesh.joints.clear();
        for vertex in &mut mesh.vertices {
            vertex.weights = [0.0; 4];
        }
    }
    let targets = Arc::new(
        MorphTargets::new(
            &scene.meshes[0].vertices,
            &[regia_asset::CpuMorphTarget {
                name: "lift".into(),
                vertex_indices: vec![0, 1, 2, 3],
                position_deltas: vec![[0.0, 0.5, 0.0]; 4],
                normal_deltas: Vec::new(),
                tangent_deltas: Vec::new(),
            }],
        )
        .expect("morph fixture"),
    );
    let mut renderer = FrameRenderer::new();
    let instances = |weight| {
        vec![MorphInstance {
            object_key: 300,
            targets: Arc::clone(&targets),
            weights: vec![weight],
            mode: MorphMode::Game,
        }]
    };
    renderer.set_morph_instances(&instances(0.0));
    let before = hold(&mut renderer, &device, &scene, false);
    assert!(renderer.screen_pass_report().screen_cache_hit);
    renderer.set_morph_instances(&instances(1.0));
    let after = render(&mut renderer, &device, &scene, false, true);
    assert_passes_refresh(&renderer);
    assert_ne!(before, after, "morph changed under stable draw keys");
}

#[test]
fn held_skin_cache_refreshes_half_resolution_gather_and_compute_skinning() {
    let _guard = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = RenderDevice::headless().expect("headless GPU");
    for compute in [false, true] {
        let mut scene = fixture(false);
        let mut renderer = FrameRenderer::new();
        renderer.set_compute_skinning(compute);
        renderer.set_ssgi_half_res(Some(true));
        let draw = |renderer: &mut FrameRenderer, scene: &regia_render::LabScene| {
            let mut frame = frame(scene, true, true);
            frame.quality.ssr = false;
            renderer
                .render_offscreen(&device, &frame)
                .expect("half-resolution frame")
                .pixels
        };
        draw(&mut renderer, &scene);
        draw(&mut renderer, &scene);
        let gathering = renderer.screen_pass_report();
        assert!(
            !gathering.ssgi_gather && gathering.ssgi_composite,
            "{gathering:?}"
        );
        let mut held = Vec::new();
        for _ in 0..HOLD {
            held = draw(&mut renderer, &scene);
        }
        assert_eq!(held, draw(&mut renderer, &scene));
        scene.meshes[0].joints[1] = JointMatrix::translation(0.0, 0.5, 0.0);
        let changed = draw(&mut renderer, &scene);
        assert_eq!(renderer.skinning_stats().instances, if compute { 2 } else { 0 });
        let passes = renderer.screen_pass_report();
        assert!(
            passes.ssao && passes.ssgi_gather && passes.ssgi_composite,
            "{passes:?}"
        );
        assert_posed_region_changed(&held, &changed, &scene);
    }
}
