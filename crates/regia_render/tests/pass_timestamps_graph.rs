// SPDX-License-Identifier: MPL-2.0
//! Per-pass GPU timestamps after the frame-graph migration (ADR-5386, burn-down J04 / M06).
//!
//! Every timestamp the frame writes goes through the frame's stamp handle, which tags it with the
//! frame-graph node whose record site was open (`FrameDispatch` publishes it). This file draws
//! Desktop High frames with GPU timing on and checks, against `render.graph`'s
//! `dispatch.recorded` for the same frame:
//!
//! - every GPU-timed pass ([`regia_render::GpuTimings::node_passes`]) is named after a node the
//!   frame recorded, and the passes come in the graph's order;
//! - every recorded node that [`regia_render::FRAME_STEPS`] says is timed has its pass (a dropped
//!   closing stamp fails here: its pass is not reported);
//! - no stamp sits outside its node ([`regia_render::GpuTimings::stamps`]): each one was written
//!   inside its owner node's record site, and the frame's first and last stamps outside every node.
//!
//! Without a timestamp mode nothing is timed (no `TIMESTAMP_QUERY`, or Metal on an Apple GPU,
//! whose stage-boundary stamps read 0, ADR-10943): the test says so on stderr and
//! checks that no stamp is reported, instead of passing on an empty list. Lavapipe has
//! timestamps, so the reference run checks everything. No golden image.

use regia_render::{
    DirectionalLightUniform, FRAME_STEPS, FrameQuality, FrameRenderer, FrameStep, GpuTimestampMode,
    GpuTimings, LabMaterial, LabMesh, LabScene, LabVertex, PostSettings, RenderDevice, RenderProfile,
    RenderProfilePreset,
};

/// One GPU test of this binary at a time: each test opens its own headless device, and concurrent
/// device create-and-drop in one process live-locks the NVIDIA driver (ADR-1438, ADR-1439). Held for
/// the whole test body, declared before the device so the device drops first (ADR-11276).
static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Frames drawn before the checked one (the first pays pipeline compiles).
const FRAMES: usize = 4;

fn scene() -> LabScene {
    let vertices = [
        LabVertex::from_pos_normal_uv([-8.0, 0.0, -8.0], [0.0, 1.0, 0.0], [0.0, 0.0]),
        LabVertex::from_pos_normal_uv([8.0, 0.0, -8.0], [0.0, 1.0, 0.0], [1.0, 0.0]),
        LabVertex::from_pos_normal_uv([8.0, 0.0, 8.0], [0.0, 1.0, 0.0], [1.0, 1.0]),
        LabVertex::from_pos_normal_uv([-8.0, 0.0, 8.0], [0.0, 1.0, 0.0], [0.0, 1.0]),
    ];
    LabScene {
        width: 160,
        height: 90,
        eye: [0.0, 1.6, 6.0],
        target: [0.0, 1.2, 0.0],
        fov_y: 0.9,
        near: 0.1,
        far: 200.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: true,
        exposure_ev: 14.5,
        ambient_lux: 20_000.0,
        double_sided: false,
        post: None,
        directional: DirectionalLightUniform::new([0.2, -0.85, -0.3], [1.0, 0.97, 0.9], 110_000.0),
        local_lights: Vec::new(),
        materials: vec![LabMaterial {
            base_color: [0.35, 0.42, 0.22, 1.0],
            roughness: 0.85,
            ..LabMaterial::default()
        }],
        meshes: vec![LabMesh {
            vertices: vertices.to_vec(),
            indices: vec![0, 2, 1, 0, 3, 2],
            material: 0,
            ..LabMesh::unskinned()
        }],
    }
}

/// Draws `FRAMES` Desktop High frames at `render_scale` with GPU timing on (moving the camera a
/// little each frame, so the screen-space passes run) and returns the last frame's timings and
/// recorded nodes. `render_offscreen` waits for the pixels, so the timings are that frame's.
fn timed_frames(device: &RenderDevice, render_scale: f32) -> (GpuTimings, Vec<&'static str>) {
    timed_frames_in(device, render_scale, None)
}

/// [`timed_frames`] with the timer forced to `mode` (`None`: the device's own mode, ADR-8828).
fn timed_frames_in(
    device: &RenderDevice,
    render_scale: f32,
    mode: Option<GpuTimestampMode>,
) -> (GpuTimings, Vec<&'static str>) {
    let mut profile = RenderProfile::from_preset(RenderProfilePreset::DesktopHigh);
    profile.render_scale = render_scale;
    let quality = FrameQuality::from_profile(&profile);
    let post = PostSettings {
        auto_exposure: false,
        exposure_ev: 14.5,
        bloom: false,
        taa: true,
        ..PostSettings::golden_deterministic()
    };
    let mut lab = scene();
    lab.post = Some(post.clone());
    let mut frame = lab.as_frame_scene_with_quality(quality);
    frame.post = Some(&post);
    frame.ibl = true;
    let mut renderer = FrameRenderer::new();
    match mode {
        None => renderer.set_gpu_timing(device, true),
        Some(mode) => {
            assert!(
                renderer.set_gpu_timing_mode(device, mode),
                "the device refused the {mode:?} timer"
            );
            assert_eq!(renderer.gpu_timestamp_mode(), mode);
        }
    }
    for i in 0..FRAMES {
        frame.eye[2] += 0.1;
        renderer
            .render_offscreen(device, &frame)
            .unwrap_or_else(|err| panic!("frame {i}: {err}"));
    }
    let report = renderer.graph_report();
    assert_eq!(
        report.dispatch.violations, 0,
        "the frame dispatch is not clean: {:?}",
        report.dispatch
    );
    (renderer.gpu_timings(), report.dispatch.recorded)
}

/// The checks of the module docs; `label` names the case in failures.
fn check_timings_against_graph(label: &str, gpu: &GpuTimings, recorded: &[&'static str]) {
    let passes = gpu.node_passes();
    let stamps = gpu.stamps();
    eprintln!("{label}: recorded {recorded:?}");
    for pass in &passes {
        eprintln!("{label}: node {} pass {} {:.3} ms", pass.node, pass.pass, pass.ms);
    }
    assert!(!recorded.is_empty(), "{label}: the frame recorded no node");
    assert!(
        !passes.is_empty(),
        "{label}: timing is on, but no GPU-timed pass maps to a node (stamps {stamps:?})"
    );

    // Every timed pass is a recorded node, and the passes follow the graph's order.
    let mut previous = 0usize;
    for pass in &passes {
        let at = recorded
            .iter()
            .position(|node| *node == pass.node)
            .unwrap_or_else(|| {
                panic!(
                    "{label}: timed pass `{}` names node `{}`, which the frame did not record: {recorded:?}",
                    pass.pass, pass.node
                )
            });
        assert!(
            at >= previous,
            "{label}: timed pass `{}` (node `{}`) comes after a later node: {passes:?} vs {recorded:?}",
            pass.pass,
            pass.node
        );
        previous = at;
    }

    // Every recorded node that the frame steps time has its timed pass.
    for step in FRAME_STEPS {
        if let FrameStep::Builtin {
            name,
            timing: Some(timing),
            ..
        } = step
            && recorded.contains(name)
        {
            assert!(
                passes.iter().any(|pass| pass.pass == *timing),
                "{label}: node `{name}` was recorded and is timed as `{timing}`, but no stamped pass reports it \
                 (a closing stamp was not written): {passes:?}"
            );
        }
    }

    // No stamp sits outside its node.
    let outside: Vec<_> = stamps.iter().filter(|stamp| !stamp.in_owner).collect();
    assert!(
        outside.is_empty(),
        "{label}: stamps written outside their node's record site: {outside:?}"
    );
    for stamp in &stamps {
        assert!(
            stamp.owner == "frame" || recorded.contains(&stamp.owner),
            "{label}: stamp {} belongs to node `{}`, which the frame did not record: {recorded:?}",
            stamp.query,
            stamp.owner
        );
    }
    assert_eq!(
        stamps.iter().filter(|stamp| stamp.owner == "frame").count(),
        2,
        "{label}: the frame's first and last stamps: {stamps:?}"
    );
}

#[test]
fn every_gpu_timed_pass_is_a_recorded_graph_node_in_graph_order() {
    let device = match RenderDevice::shared_headless() {
        Ok(device) => device,
        Err(err) => panic!("no GPU: {err}"),
    };
    if !device.capabilities.timestamp_mode.is_timed() {
        // Not a pass: nothing here can be timed, so the node mapping is not checked on this adapter.
        eprintln!(
            "SKIPPED, NOT CHECKED: {} ({:?}) runs no frame timer (no TIMESTAMP_QUERY, or Metal's stage-boundary \
             stamps, which read 0 on Apple GPUs, ADR-10943); no pass is GPU-timed, so no stamp maps \
             to a graph node. Run this test on a timestamp adapter (lavapipe, a desktop card).",
            device.capabilities.adapter_name, device.capabilities.backend
        );
        let (gpu, _) = timed_frames(&device, 1.0);
        assert!(
            gpu.node_passes().is_empty() && gpu.stamps().is_empty() && gpu.stamp_nodes.is_empty(),
            "an adapter without timestamps reported stamps: {:?}",
            gpu.stamps()
        );
        return;
    }
    // Native: no upscale node runs a temporal pass of its own.
    let (gpu, recorded) = timed_frames(&device, 1.0);
    check_timings_against_graph("native", &gpu, &recorded);
    // The 0.67 budget: TAAU upscales, so `velocity` and `taau` record and are timed.
    let (gpu, recorded) = timed_frames(&device, 0.67);
    check_timings_against_graph("taau 0.67", &gpu, &recorded);
    assert!(
        gpu.node_passes().iter().any(|pass| pass.node == "taau"),
        "the upscaled frame times no `taau` node: {:?}",
        gpu.node_passes()
    );
}

/// Timing off: the frame writes no stamp, and no pass is reported, on every adapter.
#[test]
fn timing_off_reports_no_stamp_and_no_node_pass() {
    let device = match RenderDevice::shared_headless() {
        Ok(device) => device,
        Err(err) => panic!("no GPU: {err}"),
    };
    let lab = scene();
    let frame = lab.as_frame_scene_with_quality(FrameQuality::from_profile(&RenderProfile::from_preset(
        RenderProfilePreset::DesktopHigh,
    )));
    let mut renderer = FrameRenderer::new();
    for i in 0..2 {
        renderer
            .render_offscreen(&device, &frame)
            .unwrap_or_else(|err| panic!("frame {i}: {err}"));
    }
    let gpu = renderer.gpu_timings();
    assert!(gpu.stamp_nodes.is_empty(), "{:?}", gpu.stamps());
    assert!(gpu.node_passes().is_empty(), "{:?}", gpu.node_passes());
    assert!(
        !renderer.graph_report().dispatch.recorded.is_empty(),
        "the frames recorded no node"
    );
}

/// ADR-8828: the pass-boundary timer (Metal on Apple GPUs) forced on a device that also writes
/// between passes (lavapipe, a Vulkan card), so Linux checks the Metal path. Every timed pass
/// gets a non-zero interval (a stamp written out of order reads 0: the interval saturates), the
/// stamps still map to their nodes, the sections add up to the whole frame (the chain of stamps
/// is monotonic), and both modes time the same passes. Metal cannot run this mode (its marker
/// stamps read 0 on Apple GPUs, ADR-10943): there the forced timer is refused and the test says why.
#[test]
fn forced_pass_boundary_stamps_time_every_pass_in_order() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no GPU: {err}"),
    };
    let features = device.device.features();
    eprintln!(
        "{} ({:?}): native timestamp mode {:?}, timestamp period {} ns/tick",
        device.capabilities.adapter_name,
        device.capabilities.backend,
        device.capabilities.timestamp_mode,
        device.queue.get_timestamp_period()
    );
    let backend = device.capabilities.backend;
    if !GpuTimestampMode::PassBoundaries.supported_on(backend, features) {
        eprintln!(
            "SKIPPED, NOT CHECKED: {} ({backend:?}) cannot time at pass boundaries: {}; run on lavapipe or a card",
            device.capabilities.adapter_name,
            if backend == wgpu::Backend::Metal {
                "Metal's stage-boundary marker stamps read 0 (ADR-10943)"
            } else {
                "no TIMESTAMP_QUERY"
            }
        );
        let mut renderer = FrameRenderer::new();
        assert!(!renderer.set_gpu_timing_mode(&device, GpuTimestampMode::PassBoundaries));
        assert_eq!(renderer.gpu_timestamp_mode(), GpuTimestampMode::None);
        return;
    }
    for scale in [1.0, 0.67] {
        let label = format!("pass boundaries {scale}");
        let (gpu, recorded) = timed_frames_in(&device, scale, Some(GpuTimestampMode::PassBoundaries));
        check_timings_against_graph(&label, &gpu, &recorded);
        let passes = gpu.node_passes();
        for pass in &passes {
            // `gi lookup` is the probe lookup's share of the `ssao` site: 0 without probes.
            if pass.pass == "gi lookup" {
                continue;
            }
            assert!(
                pass.ms > 0.0 && pass.ms.is_finite(),
                "{label}: pass `{}` (node `{}`) has no positive interval: {passes:?}",
                pass.pass,
                pass.node
            );
        }
        // Stamps 0 -> 16 -> 9 -> end: scene, upscale and post add up to the frame exactly when
        // the chain is in order (an out-of-order pair saturates to 0 and breaks the sum).
        let sum = gpu.scene_ms + gpu.taau_ms + gpu.post_ms;
        assert!(
            gpu.frame_ms > 0.0 && (sum - gpu.frame_ms).abs() <= 1.0e-3 * gpu.frame_ms.max(1.0),
            "{label}: scene {} + taau {} + post {} = {sum} vs frame {}",
            gpu.scene_ms,
            gpu.taau_ms,
            gpu.post_ms,
            gpu.frame_ms
        );
        eprintln!(
            "{label}: frame {:.3} ms = scene {:.3} + taau {:.3} + post {:.3}",
            gpu.frame_ms, gpu.scene_ms, gpu.taau_ms, gpu.post_ms
        );
        if GpuTimestampMode::BetweenPasses.supported_on(backend, features) {
            let (between, _) = timed_frames_in(&device, scale, Some(GpuTimestampMode::BetweenPasses));
            let names = |gpu: &GpuTimings| {
                gpu.node_passes()
                    .iter()
                    .map(|p| (p.node, p.pass))
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                names(&gpu),
                names(&between),
                "{label}: the two modes time different passes"
            );
        }
    }
}

/// ADR-8828: a mode the device cannot run is refused and leaves timing off; switching modes
/// replaces the running timer.
#[test]
fn a_forced_timer_mode_is_held_to_the_device_features() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no GPU: {err}"),
    };
    let features = device.device.features();
    let mut renderer = FrameRenderer::new();
    renderer.set_gpu_timing(&device, true);
    assert_eq!(renderer.gpu_timestamp_mode(), device.capabilities.timestamp_mode);
    for mode in [GpuTimestampMode::BetweenPasses, GpuTimestampMode::PassBoundaries] {
        let on = renderer.set_gpu_timing_mode(&device, mode);
        assert_eq!(
            on,
            mode.supported_on(device.capabilities.backend, features),
            "{mode:?}"
        );
        let expected = if on { mode } else { GpuTimestampMode::None };
        assert_eq!(renderer.gpu_timestamp_mode(), expected, "{mode:?}");
        assert_eq!(renderer.gpu_timing_enabled(), on, "{mode:?}");
    }
    assert!(!renderer.set_gpu_timing_mode(&device, GpuTimestampMode::None));
    assert_eq!(renderer.gpu_timestamp_mode(), GpuTimestampMode::None);
    renderer.set_gpu_timing(&device, false);
    assert_eq!(renderer.gpu_timestamp_mode(), GpuTimestampMode::None);
}
