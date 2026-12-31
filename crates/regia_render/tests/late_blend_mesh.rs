// SPDX-License-Identifier: MPL-2.0
//! A see-through mesh spawned after the scene has already drawn must appear on the window path.
//!
//! The window runs with warm workers, so a blended forward variant is a deferred pipeline: the
//! frame that first needs it skips that draw and a worker builds the pipeline. An opaque mesh
//! spawned the same way uses the colour pipeline built with the set, so it shows at once. A
//! capture that may wait builds the blended variant inline and shows both. A material graph on
//! the window is queued instead (`RuntimeRenderer` builds graphs off the frame): a blended draw
//! is left out until that set lands, while an opaque draw uses the standard surface. This test
//! takes the window's own draw (`FrameKeyDeferral::render_view_offscreen` into an sRGB target,
//! no capture overrides) and checks the pixels after the workers have finished.

use std::sync::{Mutex, mpsc};
use std::time::Duration;

/// The warm queue and the deferred-pipeline registry are process-wide, so the cases in this
/// binary run one at a time.
static SERIAL: Mutex<()> = Mutex::new(());

use regia_core::glam::Mat4;
use regia_ecs::prelude::Entity;
use regia_render::pipeline_warm::{blocking_scope, canonical_frame, deferred_pending, release_deferred};
use regia_render::{
    ALPHA_BLEND, ALPHA_OPAQUE, CpuMaterial, CpuMesh, DeferredViewId, ExtractedFrame, ExtractedMesh,
    ForwardResult, FrameKeyDeferral, FrameTarget, LabVertex, PipelineWarmQueue, RenderDevice,
    RuntimeRenderer, WarmTier,
};

/// The window surface format when the platform does not name one.
const WINDOW_BGRA: wgpu::TextureFormat = wgpu::TextureFormat::Bgra8UnormSrgb;

const W: u32 = 96;
const H: u32 = 64;
/// Frames drawn before the late meshes, standing in for a scene that is already on screen.
const FRAMES_BEFORE_SPAWN: usize = 4;
/// Window colour format (`RuntimeRenderer::render_window_views_offscreen` uses the same one).
const WINDOW_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;
/// Hang bound on a queue barrier. Not a timing assertion: a stuck worker must not hang the runner.
const BARRIER_LIMIT: Duration = Duration::from_secs(180);

fn entity(index: u32) -> Entity {
    Entity::from_raw_u32(index).expect("entity index")
}

fn wall(x: f32, half_h: f32) -> CpuMesh {
    let corners = [
        [x - 0.45, -half_h, 0.0],
        [x + 0.45, -half_h, 0.0],
        [x + 0.45, half_h, 0.0],
        [x - 0.45, half_h, 0.0],
    ];
    let uvs = [[0.0, 1.0], [1.0, 1.0], [1.0, 0.0], [0.0, 0.0]];
    CpuMesh {
        vertices: corners
            .into_iter()
            .zip(uvs)
            .map(|(position, uv)| LabVertex::from_pos_normal_uv(position, [0.0, 0.0, 1.0], uv))
            .collect(),
        indices: vec![0, 1, 2, 0, 2, 3],
    }
}

fn material(color: [f32; 4], blend: bool) -> CpuMaterial {
    CpuMaterial {
        base_color: color,
        alpha_mode: if blend { ALPHA_BLEND } else { ALPHA_OPAQUE },
        unlit: true,
        roughness: 1.0,
        metallic: 0.0,
        ..CpuMaterial::default()
    }
}

fn instance(index: u32, mesh: CpuMesh, material: CpuMaterial) -> ExtractedMesh {
    ExtractedMesh {
        is_static: false,
        entity: entity(index),
        mesh: std::sync::Arc::new(mesh),
        material: std::sync::Arc::new(material),
        layer: 0,
        model: Mat4::IDENTITY.to_cols_array_2d(),
        joints: Vec::new(),
        decal_layer: 0,
        uv1: None,
        shadow: regia_render::ShadowCast::Off,
        draw_indices: None,
        lod_key: 0,
        object_key_xor: u64::from(index),
        gi_proxy: false,
        lod_dither: 0.0,
    }
}

/// The scene that is already drawing, or that scene plus a late opaque quad and a late blended quad.
fn scene(late: bool) -> ExtractedFrame {
    let mut frame = canonical_frame();
    frame.directional_shadows = false;
    frame.quality.msaa_samples = 1;
    frame.depth_prepass = true;
    let view = &mut frame.views[0];
    view.camera.eye = [0.0, 0.0, 3.0];
    view.camera.target = [0.0, 0.0, 0.0];
    view.camera.fov_y = 0.9;
    view.post.auto_exposure = false;
    view.post.exposure_ev = 8.0;
    view.post.bloom = false;
    view.post.fxaa = false;
    view.post.taa = false;
    view.post.vignette = 0.0;
    view.post.film_grain = 0.0;
    frame.meshes.clear();
    frame.meshes.push(instance(
        1,
        wall(0.0, 0.15),
        material([0.35, 0.35, 0.38, 1.0], false),
    ));
    // The first quad is already in the scene, below the late pair, so the opening frames
    // have an opaque draw before anything is spawned.
    frame.meshes[0].model =
        Mat4::from_translation(regia_core::glam::Vec3::new(0.0, -1.4, 0.0)).to_cols_array_2d();
    if late {
        frame.meshes.push(instance(
            2,
            wall(-0.7, 0.7),
            material([0.95, 0.05, 0.05, 1.0], false),
        ));
        frame.meshes.push(instance(
            3,
            wall(0.7, 0.7),
            material([0.05, 0.85, 0.08, 0.85], true),
        ));
    }
    frame
}

fn draw(
    deferral: &mut FrameKeyDeferral,
    runtime: &mut RuntimeRenderer,
    queue: Option<&PipelineWarmQueue>,
    device: &RenderDevice,
    frame: &ExtractedFrame,
) -> ForwardResult {
    let view = DeferredViewId::Window {
        window: entity(7),
        view_index: 0,
    };
    let (target, _) = deferral
        .render_view_offscreen(device, queue, runtime, view, frame, 0, WINDOW_FORMAT, (W, H))
        .unwrap_or_else(|err| panic!("window view draw failed: {err}"));
    runtime
        .0
        .read_offscreen(device, target)
        .unwrap_or_else(|err| panic!("readback failed: {err}"))
}

/// The same window draw as [`draw`], into a `Bgra8UnormSrgb` target. The offscreen helper only
/// stores `Rgba8Unorm` and `Rgba8UnormSrgb`, so a real window format is rendered here directly.
fn draw_bgra(
    deferral: &mut FrameKeyDeferral,
    runtime: &mut RuntimeRenderer,
    queue: Option<&PipelineWarmQueue>,
    device: &RenderDevice,
    frame: &ExtractedFrame,
) -> Vec<u8> {
    deferral.poll(device, runtime);
    let view_id = DeferredViewId::Window {
        window: entity(7),
        view_index: 0,
    };
    let effective = deferral.resolve_view(device, queue, runtime, view_id, frame, 0, WINDOW_BGRA);
    let prev_lite = runtime.0.forward_lite_override();
    let needs_lite =
        regia_render::forward_lite::frame_tier(effective.forward_lite, prev_lite) != effective.forward_lite;
    if needs_lite {
        runtime.0.set_forward_lite(Some(effective.forward_lite));
    }
    runtime.0.set_light_extras(frame.light_extras.clone());
    runtime.0.set_occlusion_view(0);
    runtime.0.set_outdoor_portals(frame.outdoor_portals_for(0));
    let texture = device.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("late blend window"),
        size: wgpu::Extent3d {
            width: W,
            height: H,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: WINDOW_BGRA,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    let mut scene = frame.frame_scene(0, W, H);
    effective.apply_to_scene(&mut scene);
    let target = FrameTarget::full(&view, WINDOW_BGRA, W, H).with_color(Some(&texture));
    runtime.0.set_next_view_up(frame.view_up(0));
    runtime
        .0
        .render_into(device, &scene, target)
        .unwrap_or_else(|err| panic!("window view draw failed: {err}"));
    if needs_lite {
        runtime.0.set_forward_lite(prev_lite);
    }
    let mut buffers = regia_render::screenshot::ReadbackBuffers::new();
    regia_render::screenshot::read_texture_rgba(device, &texture, WINDOW_BGRA, &mut buffers)
        .unwrap_or_else(|err| panic!("readback failed: {err}"))
        .rgba
}

/// Red-dominant and green-dominant pixels. The late opaque quad is red; the late blend quad is green.
fn color_counts(pixels: &[u8]) -> (u32, u32) {
    let (texels, _) = pixels.as_chunks::<4>();
    let mut red = 0u32;
    let mut green = 0u32;
    for px in texels {
        let (r, g, b) = (px[0], px[1], px[2]);
        if r > 140 && r > g.saturating_add(40) && r > b.saturating_add(40) {
            red += 1;
        }
        if g > 80 && g > r.saturating_add(30) && g > b.saturating_add(20) {
            green += 1;
        }
    }
    (red, green)
}

/// Waits until deferred builds are done. A barrier job runs ahead of a still-queued build, so
/// the check repeats; each wait is a hang bound, not a frame-time budget.
fn drain_deferred(queue: &PipelineWarmQueue) {
    for _ in 0..8 {
        if deferred_pending() == 0 {
            return;
        }
        let (tx, rx) = mpsc::channel();
        queue.push(WarmTier::Optional, "late blend drain", move |_| {
            let _ = tx.send(());
            Ok(())
        });
        rx.recv_timeout(BARRIER_LIMIT)
            .unwrap_or_else(|_| panic!("warm queue did not reach the drain barrier"));
    }
    let left = deferred_pending();
    assert_eq!(
        left, 0,
        "the blended pipeline was still queued after the warm workers drained ({left} left)"
    );
}

#[test]
fn late_blend_mesh_appears_on_the_window_path() {
    let _serial = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let device = RenderDevice::headless().unwrap_or_else(|err| panic!("headless adapter: {err}"));
    let queue = PipelineWarmQueue::new(1);
    queue.start(&device);

    let ready = scene(false);
    let late = scene(true);
    let mut runtime = RuntimeRenderer::default();
    let mut deferral = FrameKeyDeferral::new();
    for _ in 0..FRAMES_BEFORE_SPAWN {
        let _ = draw(&mut deferral, &mut runtime, Some(&queue), &device, &ready);
    }
    // The window releases deferred builds after the first presented scene frame.
    release_deferred();

    let reference = {
        let _blocking = blocking_scope();
        let mut runtime = RuntimeRenderer::default();
        let mut deferral = FrameKeyDeferral::new();
        draw(&mut deferral, &mut runtime, None, &device, &late)
    };
    let (ref_red, ref_green) = color_counts(&reference.pixels);
    assert!(
        ref_red > 20,
        "reference opaque quad is not visible ({ref_red} red pixels)"
    );
    assert!(
        ref_green > 20,
        "reference blend quad is not visible ({ref_green} green pixels)"
    );

    // One live frame may skip the blend while its pipeline is queued. Later frames must draw it.
    let _ = draw(&mut deferral, &mut runtime, Some(&queue), &device, &late);
    drain_deferred(&queue);
    runtime.0.camera_cut();
    let shown = draw(&mut deferral, &mut runtime, Some(&queue), &device, &late);
    let (live_red, live_green) = color_counts(&shown.pixels);
    println!(
        "late blend mesh: reference red {ref_red} green {ref_green}; window red {live_red} green {live_green}"
    );
    assert!(
        live_red.saturating_mul(2) >= ref_red,
        "opaque mesh spawned after the scene was ready is missing: window {live_red} red pixels, reference {ref_red}"
    );
    assert!(
        live_green.saturating_mul(2) >= ref_green,
        "blend mesh spawned after the scene was ready is missing: window {live_green} green pixels, reference {ref_green}"
    );

    queue.shutdown();
}

/// A graph whose surface is `color` with coverage `alpha`. The material's base colour stays a
/// placeholder, so a standard-surface fallback is not this colour.
fn solid_graph(color: [f32; 3], alpha: f32) -> std::sync::Arc<regia_render::SurfaceGraph> {
    let surface = format!(
        "fn material_surface(in: regia::pbr::surface::SurfaceInput) -> regia::pbr::surface::Surface {{\n    \
         return regia::pbr::surface::Surface(vec3<f32>({:.4}, {:.4}, {:.4}), {alpha:.4}, 0.0, 1.0, \
         in.world_normal, 1.0, vec3<f32>(0.0), 0.0);\n}}\n",
        color[0], color[1], color[2]
    );
    std::sync::Arc::new(regia_render::SurfaceGraph::from_code(
        &regia_render::GraphCode::surface(surface),
    ))
}

fn graph_material(color: [f32; 3], alpha: f32, blend: bool) -> CpuMaterial {
    CpuMaterial {
        base_color: [0.0, 0.0, 0.0, 1.0],
        alpha_mode: if blend { ALPHA_BLEND } else { ALPHA_OPAQUE },
        unlit: true,
        roughness: 1.0,
        metallic: 0.0,
        surface_graph: Some(solid_graph(color, alpha)),
        ..CpuMaterial::default()
    }
}

/// The opening scene, or that scene plus a late opaque graph and a late blended graph.
fn graph_scene(late: bool) -> ExtractedFrame {
    let mut frame = scene(false);
    if late {
        frame.meshes.push(instance(
            2,
            wall(-0.7, 0.7),
            graph_material([0.95, 0.05, 0.05], 1.0, false),
        ));
        frame.meshes.push(instance(
            3,
            wall(0.7, 0.7),
            graph_material([0.05, 0.85, 0.08], 0.85, true),
        ));
    }
    frame
}

#[test]
fn late_blend_graph_mesh_appears_on_the_window_path() {
    let _serial = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let device = RenderDevice::headless().unwrap_or_else(|err| panic!("headless adapter: {err}"));
    let queue = PipelineWarmQueue::new(1);
    queue.start(&device);

    let ready = graph_scene(false);
    let late = graph_scene(true);
    let mut runtime = RuntimeRenderer::default();
    let mut deferral = FrameKeyDeferral::new();
    for _ in 0..FRAMES_BEFORE_SPAWN {
        let _ = draw(&mut deferral, &mut runtime, Some(&queue), &device, &ready);
    }
    release_deferred();

    // A capture builds the graph on the frame that draws it. The window queues it.
    let reference = {
        let _blocking = blocking_scope();
        let mut runtime = RuntimeRenderer::default();
        runtime.0.set_async_material_graphs(false);
        let mut deferral = FrameKeyDeferral::new();
        draw(&mut deferral, &mut runtime, None, &device, &late)
    };
    let (ref_red, ref_green) = color_counts(&reference.pixels);
    assert!(
        ref_red > 20,
        "reference opaque graph is not visible ({ref_red} red pixels)"
    );
    assert!(
        ref_green > 20,
        "reference blend graph is not visible ({ref_green} green pixels)"
    );

    let _ = draw(&mut deferral, &mut runtime, Some(&queue), &device, &late);
    let settled = runtime.0.settle_material_graphs_for(BARRIER_LIMIT);
    let stats = runtime.0.material_graph_stats();
    assert!(
        settled,
        "material graph build still pending after the hang bound (ready {} pending {} failed {} skipped {})",
        stats.ready, stats.pending, stats.failed, stats.skipped_draws
    );
    drain_deferred(&queue);
    runtime.0.camera_cut();
    let shown = draw(&mut deferral, &mut runtime, Some(&queue), &device, &late);
    let (live_red, live_green) = color_counts(&shown.pixels);
    let stats = runtime.0.material_graph_stats();
    println!(
        "late blend graph: reference red {ref_red} green {ref_green}; window red {live_red} green {live_green}; skipped {} fallback {}",
        stats.skipped_draws, stats.fallback_draws
    );
    assert!(
        live_red.saturating_mul(2) >= ref_red,
        "opaque graph spawned after the scene was ready is missing: window {live_red} red pixels, reference {ref_red}"
    );
    assert!(
        live_green.saturating_mul(2) >= ref_green,
        "blend graph spawned after the scene was ready is missing: window {live_green} green pixels, reference {ref_green} (skipped {}, fallback {})",
        stats.skipped_draws,
        stats.fallback_draws
    );

    queue.shutdown();
}

fn expect_visible(label: &str, reference: &[u8], live: &[u8]) {
    let (ref_red, ref_green) = color_counts(reference);
    let (live_red, live_green) = color_counts(live);
    println!("{label}: reference red {ref_red} green {ref_green}; window red {live_red} green {live_green}");
    assert!(
        ref_red > 20,
        "{label}: reference opaque quad is not visible ({ref_red} red pixels)"
    );
    assert!(
        ref_green > 20,
        "{label}: reference blend quad is not visible ({ref_green} green pixels)"
    );
    assert!(
        live_red.saturating_mul(2) >= ref_red,
        "{label}: opaque mesh spawned after the scene was ready is missing: window {live_red} red pixels, reference {ref_red}"
    );
    assert!(
        live_green.saturating_mul(2) >= ref_green,
        "{label}: blend mesh spawned after the scene was ready is missing: window {live_green} green pixels, reference {ref_green}"
    );
}

/// A see-through mesh spawned into a window whose colour format is `Bgra8UnormSrgb`.
#[test]
fn late_blend_mesh_appears_in_the_bgra_window() {
    let _serial = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let device = RenderDevice::headless().unwrap_or_else(|err| panic!("headless adapter: {err}"));
    let queue = PipelineWarmQueue::new(1);
    queue.start(&device);

    let ready = scene(false);
    let late = scene(true);
    let mut runtime = RuntimeRenderer::default();
    let mut deferral = FrameKeyDeferral::new();
    for _ in 0..FRAMES_BEFORE_SPAWN {
        let _ = draw_bgra(&mut deferral, &mut runtime, Some(&queue), &device, &ready);
    }
    release_deferred();
    let reference = {
        let _blocking = blocking_scope();
        let mut runtime = RuntimeRenderer::default();
        let mut deferral = FrameKeyDeferral::new();
        draw_bgra(&mut deferral, &mut runtime, None, &device, &late)
    };
    let _ = draw_bgra(&mut deferral, &mut runtime, Some(&queue), &device, &late);
    drain_deferred(&queue);
    runtime.0.camera_cut();
    let shown = draw_bgra(&mut deferral, &mut runtime, Some(&queue), &device, &late);
    expect_visible("late blend bgra", &reference, &shown);

    let ready = graph_scene(false);
    let late = graph_scene(true);
    let mut runtime = RuntimeRenderer::default();
    let mut deferral = FrameKeyDeferral::new();
    for _ in 0..FRAMES_BEFORE_SPAWN {
        let _ = draw_bgra(&mut deferral, &mut runtime, Some(&queue), &device, &ready);
    }
    let reference = {
        let _blocking = blocking_scope();
        let mut runtime = RuntimeRenderer::default();
        runtime.0.set_async_material_graphs(false);
        let mut deferral = FrameKeyDeferral::new();
        draw_bgra(&mut deferral, &mut runtime, None, &device, &late)
    };
    let _ = draw_bgra(&mut deferral, &mut runtime, Some(&queue), &device, &late);
    let settled = runtime.0.settle_material_graphs_for(BARRIER_LIMIT);
    assert!(settled, "bgra material graph build still pending");
    drain_deferred(&queue);
    runtime.0.camera_cut();
    let shown = draw_bgra(&mut deferral, &mut runtime, Some(&queue), &device, &late);
    expect_visible("late blend graph bgra", &reference, &shown);

    queue.shutdown();
}
