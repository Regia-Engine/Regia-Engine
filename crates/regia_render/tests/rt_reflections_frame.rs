// SPDX-License-Identifier: MPL-2.0
//! Ray-traced reflections, part 1 (ADR-10115, `book/agents/rt-reflections.md`).
//!
//! A red box floats over a mirror floor, seen from in front and above, so the floor pixel that
//! reflects the box's centre is known analytically: the pixel the box's centre mirrored through
//! the floor plane projects to. The trace needs a device with hardware ray queries: those tests
//! print `skipped: no ray queries on <adapter>` and return elsewhere (lavapipe without
//! `VK_KHR_ray_query`), and run on lavapipe builds that expose ray queries and on cards. The
//! switch-off and unsupported tests run on every adapter.

use regia_render::{
    DirectionalLightUniform, FrameQuality, FrameRenderer, LabMaterial, LabMesh, LabScene, PostSettings,
    RenderDevice, RtReflectionsImage, RtReflectionsReason, RtReflectionsSettings, box_mesh, translate_mesh,
};

const W: u32 = 192;
const H: u32 = 144;
/// Half extent of the floating box, metres.
const BOX_HALF: f32 = 1.0;
/// The box's centre above the floor, metres.
const BOX_Y: f32 = 3.0;
const EYE: [f32; 3] = [0.0, 4.0, 12.0];
const TARGET: [f32; 3] = [0.0, 0.0, 0.0];
const FOV_Y: f32 = 0.9;

/// The floor's perceptual roughness and the box's.
fn scene(floor_roughness: f32) -> LabScene {
    let (fv, fi) = box_mesh([40.0, 0.05, 40.0]);
    let (bv, bi) = box_mesh([BOX_HALF, BOX_HALF, BOX_HALF]);
    LabScene {
        width: W,
        height: H,
        eye: EYE,
        target: TARGET,
        fov_y: FOV_Y,
        near: 0.1,
        far: 200.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: false,
        exposure_ev: 12.0,
        ambient_lux: 2_000.0,
        double_sided: false,
        post: None,
        directional: DirectionalLightUniform::new([0.3, -1.0, -0.2], [1.0; 3], 20_000.0),
        local_lights: Vec::new(),
        materials: vec![
            LabMaterial {
                base_color: [0.6, 0.6, 0.6, 1.0],
                metallic: 1.0,
                roughness: floor_roughness,
                ..LabMaterial::default()
            },
            LabMaterial {
                base_color: [0.9, 0.02, 0.02, 1.0],
                roughness: 0.9,
                ..LabMaterial::default()
            },
        ],
        meshes: vec![
            LabMesh {
                vertices: translate_mesh(&fv, [0.0, -0.05, 0.0]),
                indices: fi,
                material: 0,
                ..LabMesh::unskinned()
            },
            LabMesh {
                vertices: translate_mesh(&bv, [0.0, BOX_Y, 0.0]),
                indices: bi,
                material: 1,
                ..LabMesh::unskinned()
            },
        ],
    }
}

/// One frame with the post stack (linear HDR, the forward pass's roughness in the HDR alpha).
fn draw(device: &RenderDevice, renderer: &mut FrameRenderer, lab: &LabScene) -> Vec<u8> {
    let post = PostSettings::default();
    let mut frame = lab.as_frame_scene_with_quality(FrameQuality::LAB);
    frame.post = Some(&post);
    renderer.render_offscreen(device, &frame).expect("frame").pixels
}

fn on(cutoff: f32) -> RtReflectionsSettings {
    RtReflectionsSettings {
        on: true,
        roughness_cutoff: cutoff,
        ..RtReflectionsSettings::default()
    }
}

/// The full-resolution pixel a world point lands on, with the frame's camera.
fn project(world: [f32; 3]) -> (u32, u32) {
    let view = regia_core::glam::camera::rh::view::look_at_mat4(
        EYE.into(),
        TARGET.into(),
        regia_core::glam::Vec3::Y,
    );
    let proj =
        regia_core::glam::camera::rh::proj::directx::perspective(FOV_Y, W as f32 / H as f32, 0.1, 200.0);
    let clip = proj * view * regia_core::glam::Vec3::from(world).extend(1.0);
    let ndc = clip.truncate() / clip.w;
    (
        ((ndc.x * 0.5 + 0.5) * W as f32) as u32,
        ((0.5 - ndc.y * 0.5) * H as f32) as u32,
    )
}

/// The floor pixel that reflects the box's centre: the centre mirrored through the floor plane.
fn mirrored_box() -> (u32, u32) {
    project([0.0, -BOX_Y, 0.0])
}

/// A floor pixel whose reflection sees only sky: well to the side of the box's mirror image.
fn open_floor() -> (u32, u32) {
    project([-7.0, 0.0, 4.0])
}

/// The reflection texel over full-resolution pixel `p` (half resolution: one texel per 2x2).
fn texel(image: &RtReflectionsImage, p: (u32, u32)) -> [f32; 4] {
    let scale = W / image.width;
    image.texel(p.0 / scale, p.1 / scale).expect("inside the image")
}

/// Red dominates: the reflected radiance is the box's red base colour.
fn is_red(t: [f32; 4]) -> bool {
    t[3] > 0.5 && t[0] > 4.0 * t[1].max(1e-6) && t[0] > 4.0 * t[2].max(1e-6)
}

fn red_share(pixels: &[u8], p: (u32, u32)) -> f32 {
    let i = ((p.1 * W + p.0) * 4) as usize;
    let (r, g, b) = (
        f32::from(pixels[i]),
        f32::from(pixels[i + 1]),
        f32::from(pixels[i + 2]),
    );
    r / (r + g + b).max(1.0)
}

/// The acceptance case: a mirror floor reflects the red box at the analytically mirrored pixel and
/// nowhere else, and the composite carries it into the final frame.
#[test]
fn rt_reflections_mirror_floor_hits_the_mirrored_cube() {
    let Some(device) = regia_test_utils::hwrt::ray_query_device() else {
        return;
    };
    let lab = scene(0.05);
    let mut off = FrameRenderer::new();
    let plain = draw(&device, &mut off, &lab);

    let mut renderer = FrameRenderer::new();
    renderer.set_rt_reflections(on(0.4)).expect("valid settings");
    let traced = draw(&device, &mut renderer, &lab);
    let report = renderer.rt_reflections_report();
    assert!(report.active, "{report:?}");
    assert_eq!(report.reason, None, "{report:?}");
    assert_eq!(report.dispatches, 1);
    assert_eq!(report.composites, 1);
    assert_eq!(report.size, (W / 2, H / 2));
    let image = renderer
        .read_rt_reflections(&device)
        .expect("readback")
        .expect("a traced frame");
    assert_eq!((image.width, image.height), (W / 2, H / 2));

    let mirror = mirrored_box();
    let hit = texel(&image, mirror);
    assert!(
        is_red(hit),
        "the floor at {mirror:?} must reflect the red box: {hit:?}"
    );

    let open = open_floor();
    let sky = texel(&image, open);
    assert!(
        sky[3] > 0.5,
        "the open floor at {open:?} is a mirror and is traced: {sky:?}"
    );
    assert!(
        !is_red(sky),
        "the open floor at {open:?} reflects sky, not the box: {sky:?}"
    );

    // Only the box's mirror image is red: no traced texel far from it is.
    let (mx, my) = (mirror.0 / 2, mirror.1 / 2);
    let mut stray = Vec::new();
    for y in 0..image.height {
        for x in 0..image.width {
            let far = x.abs_diff(mx) > 24 || y.abs_diff(my) > 24;
            if far && is_red(image.texel(x, y).unwrap_or_default()) {
                stray.push((x, y));
            }
        }
    }
    assert!(
        stray.is_empty(),
        "red reflections away from the mirror image: {:?}",
        &stray[..stray.len().min(8)]
    );

    // The composite reads the texture: the final frame is redder there than without the trace.
    let (before, after) = (red_share(&plain, mirror), red_share(&traced, mirror));
    assert!(
        after > before + 0.05,
        "the composited frame at {mirror:?} must take the reflection: red share {before:.3} -> {after:.3}"
    );
    assert!(red_share(&traced, open) <= 0.5, "the open floor stays grey");
}

/// A surface at or above the cutoff is not traced: the same floor at roughness 0.6 holds nothing
/// at the mirrored pixel under the default 0.4 cutoff, and is traced again once the cutoff is
/// raised above it.
#[test]
fn rt_reflections_rough_surface_is_skipped() {
    let Some(device) = regia_test_utils::hwrt::ray_query_device() else {
        return;
    };
    let lab = scene(0.6);
    let mut renderer = FrameRenderer::new();
    renderer.set_rt_reflections(on(0.4)).expect("valid settings");
    draw(&device, &mut renderer, &lab);
    assert!(renderer.rt_reflections_report().active);
    let image = renderer
        .read_rt_reflections(&device)
        .expect("readback")
        .expect("traced");
    let mirror = mirrored_box();
    assert_eq!(
        texel(&image, mirror),
        [0.0; 4],
        "a 0.6 floor is above the 0.4 cutoff"
    );
    assert_eq!(texel(&image, open_floor()), [0.0; 4]);
    // The box (0.9) is never traced.
    assert_eq!(texel(&image, project([0.0, BOX_Y, BOX_HALF])), [0.0; 4]);

    renderer.set_rt_reflections(on(0.9)).expect("valid settings");
    draw(&device, &mut renderer, &lab);
    let image = renderer
        .read_rt_reflections(&device)
        .expect("readback")
        .expect("traced");
    let hit = texel(&image, mirror);
    assert!(
        hit[3] > 0.5 && is_red(hit),
        "under a 0.9 cutoff the 0.6 floor is traced: {hit:?}"
    );
}

/// The switch off (the default): the graph does not hold the node, nothing is dispatched or made,
/// and nothing can be read back. Runs on every adapter.
#[test]
fn rt_reflections_off_dispatches_nothing() {
    let device = RenderDevice::shared_headless().expect("lavapipe");
    let lab = scene(0.05);
    let mut renderer = FrameRenderer::new();
    assert_eq!(renderer.rt_reflections(), RtReflectionsSettings::default());
    for _ in 0..2 {
        draw(&device, &mut renderer, &lab);
    }
    let report = renderer.rt_reflections_report();
    assert!(!report.active);
    assert_eq!(report.reason, Some(RtReflectionsReason::Off));
    assert_eq!(report.dispatches, 0);
    assert_eq!(report.composites, 0);
    assert_eq!(report.resource_builds, 0);
    assert!(renderer.read_rt_reflections(&device).expect("readback").is_none());
    let graph = renderer.graph_report();
    assert!(
        !graph.graph.nodes.iter().any(|n| n.name == "rt_reflections"),
        "the graph holds the node only while the switch is on"
    );
    assert!(!graph.dispatch.recorded.contains(&"rt_reflections"));
    assert!(!graph.dispatch.inactive.contains(&"rt_reflections"));
    assert!(graph.dispatch.skipped.is_empty(), "{:?}", graph.dispatch);

    // On, then off again: the node leaves the graph and the counters stand still.
    renderer.set_rt_reflections(on(0.4)).expect("valid settings");
    assert!(
        renderer
            .graph_report()
            .graph
            .nodes
            .iter()
            .any(|n| n.name == "rt_reflections")
    );
    renderer
        .set_rt_reflections(RtReflectionsSettings::default())
        .expect("valid settings");
    draw(&device, &mut renderer, &lab);
    let graph = renderer.graph_report();
    assert!(!graph.graph.nodes.iter().any(|n| n.name == "rt_reflections"));
    assert!(!graph.dispatch.recorded.contains(&"rt_reflections"));
}

/// A device without ray queries (the shared headless device never asks for them): the switch
/// stays on, the node is held but inactive, nothing is dispatched or made, and the report says
/// `rt_unsupported`. Runs on every adapter.
#[test]
fn rt_reflections_without_ray_queries_reports_unsupported() {
    let device = RenderDevice::shared_headless().expect("lavapipe");
    assert!(
        !device
            .device
            .features()
            .contains(wgpu::Features::EXPERIMENTAL_RAY_QUERY),
        "the default device carries no experimental feature"
    );
    let lab = scene(0.05);
    let mut renderer = FrameRenderer::new();
    renderer.set_rt_reflections(on(0.4)).expect("valid settings");
    draw(&device, &mut renderer, &lab);
    let report = renderer.rt_reflections_report();
    assert!(!report.active);
    assert_eq!(report.reason, Some(RtReflectionsReason::Unsupported));
    assert_eq!(
        report.reason.map(RtReflectionsReason::code),
        Some("rt_unsupported")
    );
    assert_eq!(report.dispatches, 0);
    assert_eq!(report.resource_builds, 0);
    let graph = renderer.graph_report();
    assert!(
        graph.dispatch.inactive.contains(&"rt_reflections"),
        "{:?}",
        graph.dispatch
    );
    assert!(!graph.dispatch.recorded.contains(&"rt_reflections"));
    assert_eq!(graph.dispatch.violations, 0, "{:?}", graph.dispatch);
}

/// What the pass costs on this adapter, printed (`--nocapture`), never asserted: the mirror scene
/// at 1080p with GPU timing on, the switch off and (with ray queries) on, interleaved per round so
/// a drifting card affects both alike. Run it on the card being measured.
#[test]
#[ignore = "a measurement for a real adapter (book/agents/rt-reflections.md)"]
fn rt_reflections_cost_on_this_adapter() {
    let device = RenderDevice::headless_with_ray_queries().expect("device");
    let has_rq = device
        .device
        .features()
        .contains(wgpu::Features::EXPERIMENTAL_RAY_QUERY);
    println!(
        "adapter: {} (ray queries: {has_rq})",
        device.adapter.get_info().name
    );
    let mut lab = scene(0.05);
    lab.width = 1920;
    lab.height = 1080;
    // (switch, denoiser): off, the raw trace (part 1's composite) and the denoised trace (ADR-10185).
    let mut modes = vec![(false, false)];
    if has_rq {
        modes.push((true, false));
        modes.push((true, true));
    }
    let mut renderers: Vec<FrameRenderer> = modes
        .iter()
        .map(|&(on_switch, denoise)| {
            let mut renderer = FrameRenderer::new();
            renderer.set_gpu_timing(&device, true);
            if on_switch {
                renderer
                    .set_rt_reflections(RtReflectionsSettings { denoise, ..on(0.4) })
                    .expect("valid settings");
            }
            renderer
        })
        .collect();
    let post = PostSettings::default();
    let (rounds, frames) = (6, 16);
    let mut sums = vec![(0.0f64, 0.0f64, 0u32); modes.len()];
    for round in 0..rounds {
        for (m, renderer) in renderers.iter_mut().enumerate() {
            for i in 0..frames {
                // The camera moves every frame: a held view would reuse its screen passes.
                let mut moved = lab.clone();
                moved.eye[0] += 0.01 * (round * frames + i + 1) as f32;
                let mut frame = moved.as_frame_scene_with_quality(FrameQuality::LAB);
                frame.post = Some(&post);
                let start = std::time::Instant::now();
                renderer.render_offscreen(&device, &frame).expect("frame");
                let wall = start.elapsed().as_secs_f64() * 1000.0;
                // The first round and the first half of every run warm up.
                if round > 0 && i >= frames / 2 {
                    sums[m].0 += wall;
                    sums[m].1 += f64::from(renderer.gpu_timings().frame_ms);
                    sums[m].2 += 1;
                }
            }
        }
    }
    for (m, &(on_switch, denoise)) in modes.iter().enumerate() {
        let (wall, gpu, n) = sums[m];
        let report = renderers[m].rt_reflections_report();
        println!(
            "rt_reflections {:>8}: frame (wall, with readback) {:8.3} ms, gpu frame {:7.3} ms over {n} frames, dispatches {}, denoise dispatches {}",
            match (on_switch, denoise) {
                (false, _) => "off",
                (true, false) => "raw",
                (true, true) => "denoised",
            },
            wall / f64::from(n.max(1)),
            gpu / f64::from(n.max(1)),
            report.dispatches,
            report.denoise_dispatches,
        );
    }
}
