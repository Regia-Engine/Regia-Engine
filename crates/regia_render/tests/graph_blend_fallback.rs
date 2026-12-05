// SPDX-License-Identifier: MPL-2.0
//! What a material-graph draw shows while its pipeline set builds on the graph workers
//! (`LabMaterial::graph_fallback`, ADR-13210).
//!
//! A graph that supplies a film's colour and coverage keeps `base_color` as a placeholder (here
//! opaque black). While its set builds, a blended or additive draw is left out of the frame, so
//! the frame matches one without the film; once the set lands the graph's look draws. Opaque
//! draws keep the standard surface meanwhile. A blended graph pane casts its translucent sun
//! shadow once ready, and casts nothing while it is left out.

use std::sync::Arc;

use regia_core::glam::Mat4;
use regia_render::{
    ALPHA_ADDITIVE, ALPHA_BLEND, ALPHA_OPAQUE, DirectionalLightUniform, FrameMesh, FrameQuality,
    FrameRenderer, FrameScene, GraphCode, GraphFallback, GraphReadiness, LabMaterial, LabVertex,
    PostSettings, RenderDevice, ShadowCast, SurfaceGraph,
};

const W: u32 = 64;
const H: u32 = 64;

/// Serialises device creation and teardown across this binary's test threads (concurrent
/// Vulkan device churn can live-lock the NVIDIA driver, ADR-1438).
static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn device() -> Option<RenderDevice> {
    match RenderDevice::headless() {
        Ok(device) => Some(device),
        Err(err) => {
            eprintln!("skip graph blend fallback: {err}");
            None
        }
    }
}

/// A square of half-size `h` in the plane `z = z`, facing +z (towards the camera).
fn wall(h: f32, z: f32) -> (Vec<LabVertex>, Vec<u32>) {
    let corners = [[-h, -h, z], [h, -h, z], [h, h, z], [-h, h, z]];
    let uvs = [[0.0, 1.0], [1.0, 1.0], [1.0, 0.0], [0.0, 0.0]];
    let vertices = corners
        .into_iter()
        .zip(uvs)
        .map(|(position, uv)| LabVertex::from_pos_normal_uv(position, [0.0, 0.0, 1.0], uv))
        .collect();
    (vertices, vec![0, 1, 2, 0, 2, 3])
}

/// A horizontal square of half-size `h` at height `y`, facing up.
fn square(h: f32, y: f32) -> (Vec<LabVertex>, Vec<u32>) {
    let corners = [[-h, y, -h], [h, y, -h], [h, y, h], [-h, y, h]];
    let uvs = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];
    let vertices = corners
        .into_iter()
        .zip(uvs)
        .map(|(position, uv)| LabVertex::from_pos_normal_uv(position, [0.0, 1.0, 0.0], uv))
        .collect();
    (vertices, vec![0, 2, 1, 0, 3, 2])
}

/// A graph whose surface is `color` with coverage `alpha`, ignoring the material's factors.
fn graph(color: [f32; 3], alpha: f32) -> Arc<SurfaceGraph> {
    let code = format!(
        "fn material_surface(in: regia::pbr::surface::SurfaceInput) -> regia::pbr::surface::Surface {{\n    \
         return regia::pbr::surface::Surface(vec3<f32>({:.4}, {:.4}, {:.4}), {alpha:.4}, 0.0, 1.0, \
         in.world_normal, 1.0, vec3<f32>(0.0), 0.0);\n}}\n",
        color[0], color[1], color[2]
    );
    Arc::new(SurfaceGraph::from_code(&GraphCode {
        surface: code.into(),
        vertex: None,
        uv1: false,
    }))
}

/// A graph material over a placeholder base: the graph supplies the look.
fn graph_material(base: [f32; 4], alpha_mode: u32, surface: Arc<SurfaceGraph>) -> LabMaterial {
    LabMaterial {
        base_color: base,
        alpha_mode,
        roughness: 1.0,
        surface_graph: Some(surface),
        ..LabMaterial::default()
    }
}

fn backdrop_material() -> LabMaterial {
    LabMaterial {
        base_color: [0.45, 0.45, 0.45, 1.0],
        roughness: 1.0,
        ..LabMaterial::default()
    }
}

fn mesh<'a>(
    key: u64,
    geometry: &'a (Vec<LabVertex>, Vec<u32>),
    material: &'a LabMaterial,
    shadow: ShadowCast,
) -> FrameMesh<'a> {
    FrameMesh {
        is_static: false,
        mesh_key: key,
        material_key: key + 100,
        object_key: key + 200,
        vertices: &geometry.0,
        indices: &geometry.1,
        material,
        model: Mat4::IDENTITY.to_cols_array_2d(),
        joints: &[],
        receiver_layer: 0,
        shadow,
        uv1: &[],
        lod_dither: 0.0,
    }
}

/// The camera looks down -z at a grey backdrop; the film sits between them.
fn wall_scene(meshes: Vec<FrameMesh<'_>>) -> FrameScene<'_> {
    FrameScene {
        width: W,
        height: H,
        eye: [0.0, 0.0, 3.0],
        target: [0.0, 0.0, 0.0],
        fov_y: 0.8,
        near: 0.1,
        far: 40.0,
        depth_prepass: false,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 12.0,
        ambient_lux: 5_000.0,
        double_sided: false,
        post: None,
        fog: regia_render::FogSettings::default(),
        directional: DirectionalLightUniform::new([0.0, -0.3, -1.0], [1.0; 3], 15_000.0),
        local_lights: &[],
        quality: FrameQuality::LAB,
        meshes,
    }
}

/// Mean RGBA8 colour of the 9×9 block at the image centre (inside the film).
fn centre(pixels: &[u8]) -> [f32; 3] {
    let mut sum = [0.0f32; 3];
    for y in H / 2 - 4..=H / 2 + 4 {
        for x in W / 2 - 4..=W / 2 + 4 {
            let i = ((y * W + x) * 4) as usize;
            for c in 0..3 {
                sum[c] += f32::from(pixels[i + c]) / 81.0;
            }
        }
    }
    sum
}

/// Largest per-channel difference over the whole image.
fn max_diff(a: &[u8], b: &[u8]) -> u8 {
    assert_eq!(a.len(), b.len(), "image sizes differ");
    a.iter().zip(b).map(|(x, y)| x.abs_diff(*y)).max().unwrap_or(0)
}

/// The frame with only the backdrop, on a fresh renderer.
fn backdrop_only(device: &RenderDevice) -> Vec<u8> {
    let back = wall(3.0, -1.0);
    let back_mat = backdrop_material();
    FrameRenderer::new()
        .render_offscreen(
            device,
            &wall_scene(vec![mesh(1, &back, &back_mat, ShadowCast::All)]),
        )
        .expect("backdrop frame")
        .pixels
}

/// Two frames of the backdrop and `film` on one async renderer: the first while the film's
/// set builds, the second after every build landed. Returns both images and the counters
/// after the first.
fn pending_then_ready(
    device: &RenderDevice,
    film: &LabMaterial,
) -> (Vec<u8>, Vec<u8>, regia_render::GraphPipelineStats) {
    let back = wall(3.0, -1.0);
    let back_mat = backdrop_material();
    let pane = wall(0.6, 0.0);
    let meshes = || {
        vec![
            mesh(1, &back, &back_mat, ShadowCast::All),
            mesh(2, &pane, film, ShadowCast::All),
        ]
    };
    let mut renderer = FrameRenderer::new();
    renderer.set_async_material_graphs(true);
    let first = renderer
        .render_offscreen(device, &wall_scene(meshes()))
        .expect("pending frame")
        .pixels;
    let stats = renderer.material_graph_stats();
    renderer.settle_material_graphs();
    let second = renderer
        .render_offscreen(device, &wall_scene(meshes()))
        .expect("ready frame")
        .pixels;
    assert_eq!(renderer.material_graph_stats().pending, 0, "every build landed");
    (first, second, stats)
}

#[test]
fn a_black_base_blended_graph_draws_nothing_while_pending_and_its_graph_after() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = device() else { return };
    let reference = backdrop_only(&device);
    let film = graph_material([0.0, 0.0, 0.0, 1.0], ALPHA_BLEND, graph([0.95, 0.55, 0.1], 0.6));
    let (pending, ready, stats) = pending_then_ready(&device, &film);
    assert!(
        stats.pending >= 1,
        "the first frame queued the film's set: {stats:?}"
    );
    let diff = max_diff(&pending, &reference);
    assert!(
        diff <= 2,
        "while its set builds the blended film draws nothing (max diff {diff} from the frame \
         without it; centre {:?} vs {:?})",
        centre(&pending),
        centre(&reference)
    );
    // Ready: the graph's orange at 60 % over the grey backdrop.
    let (r, g) = (centre(&ready), centre(&reference));
    assert!(
        r[0] > g[0] + 10.0 && r[2] + 10.0 < g[2],
        "once ready the graph's look draws: centre {r:?}, backdrop {g:?}"
    );
}

#[test]
fn an_additive_graph_draws_nothing_while_pending() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = device() else { return };
    let reference = backdrop_only(&device);
    // A white placeholder base: the standard additive surface would brighten the backdrop.
    let film = graph_material([1.0, 1.0, 1.0, 1.0], ALPHA_ADDITIVE, graph([0.0, 0.3, 0.0], 1.0));
    let (pending, ready, _) = pending_then_ready(&device, &film);
    let diff = max_diff(&pending, &reference);
    assert!(
        diff <= 2,
        "while its set builds the additive film draws nothing (max diff {diff}; centre {:?} vs {:?})",
        centre(&pending),
        centre(&reference)
    );
    // Ready: the graph's green adds on top. The standard specular of the additive surface adds
    // a little to every channel, so green must rise well past the other two.
    let (r, g) = (centre(&ready), centre(&reference));
    let rise = [r[0] - g[0], r[1] - g[1], r[2] - g[2]];
    assert!(
        rise[1] > 20.0 && rise[1] > 4.0 * rise[0].abs() && rise[1] > 4.0 * rise[2].abs(),
        "once ready the graph adds mostly green: centre {r:?}, backdrop {g:?}"
    );
}

#[test]
fn an_opaque_graph_keeps_the_standard_surface_while_pending() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = device() else { return };
    let reference = backdrop_only(&device);
    let film = graph_material([0.0, 0.0, 0.0, 1.0], ALPHA_OPAQUE, graph([0.95, 0.55, 0.1], 1.0));
    let (pending, _, stats) = pending_then_ready(&device, &film);
    assert!(stats.fallback_draws >= 1, "the opaque draw fell back: {stats:?}");
    assert_eq!(
        stats.skipped_draws, 0,
        "no opaque draw is skipped by default: {stats:?}"
    );
    // A black base still reflects a little ambient specular (about 17 of 255 here); the grey
    // backdrop reads about 180.
    let (p, g) = (centre(&pending), centre(&reference));
    assert!(
        p.iter().all(|c| *c < 40.0) && g[0] > 100.0,
        "the opaque fallback draws the black standard surface: centre {p:?}, backdrop {g:?}"
    );
}

#[test]
fn the_fallback_policy_overrides_the_alpha_mode_split() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = device() else { return };
    let reference = backdrop_only(&device);

    // Auto on a blended film: skipped and counted.
    let film = graph_material([0.0, 0.0, 0.0, 1.0], ALPHA_BLEND, graph([0.95, 0.55, 0.1], 0.6));
    let (_, _, stats) = pending_then_ready(&device, &film);
    assert!(
        stats.skipped_draws >= 1,
        "the blended draw was skipped: {stats:?}"
    );
    assert_eq!(stats.fallback_draws, 0, "and did not fall back: {stats:?}");

    // Standard on a blended film: the black placeholder draws, as before the policy existed.
    let standard = LabMaterial {
        graph_fallback: GraphFallback::Standard,
        ..film.clone()
    };
    let (pending, _, stats) = pending_then_ready(&device, &standard);
    assert!(stats.fallback_draws >= 1 && stats.skipped_draws == 0, "{stats:?}");
    assert!(
        centre(&pending).iter().all(|c| *c < 40.0),
        "Standard draws the placeholder: {:?}",
        centre(&pending)
    );

    // Skip on an opaque surface: left out until ready.
    let opaque = graph_material([0.0, 0.0, 0.0, 1.0], ALPHA_OPAQUE, graph([0.95, 0.55, 0.1], 1.0));
    let skip = LabMaterial {
        graph_fallback: GraphFallback::Skip,
        ..opaque
    };
    let (pending, ready, stats) = pending_then_ready(&device, &skip);
    assert!(stats.skipped_draws >= 1 && stats.fallback_draws == 0, "{stats:?}");
    let diff = max_diff(&pending, &reference);
    assert!(diff <= 2, "Skip leaves the opaque draw out (max diff {diff})");
    let (r, g) = (centre(&ready), centre(&reference));
    assert!(r[0] > g[0] + 10.0, "once ready the graph draws: {r:?} vs {g:?}");
}

#[test]
fn the_policy_reads_the_materials_own_alpha_mode() {
    assert!(GraphFallback::Auto.skips(ALPHA_BLEND));
    assert!(GraphFallback::Auto.skips(regia_render::ALPHA_PREMULTIPLIED));
    assert!(GraphFallback::Auto.skips(ALPHA_ADDITIVE));
    assert!(!GraphFallback::Auto.skips(ALPHA_OPAQUE));
    assert!(!GraphFallback::Auto.skips(regia_render::ALPHA_MASK));
    assert!(!GraphFallback::Standard.skips(ALPHA_BLEND));
    assert!(GraphFallback::Skip.skips(ALPHA_OPAQUE));
    assert_eq!(LabMaterial::default().graph_fallback, GraphFallback::Auto);
}

#[test]
fn readiness_follows_the_set_from_unrequested_to_ready() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = device() else { return };
    let back = wall(3.0, -1.0);
    let back_mat = backdrop_material();
    let pane = wall(0.6, 0.0);
    let film = graph_material([0.0, 0.0, 0.0, 1.0], ALPHA_BLEND, graph([0.2, 0.7, 0.4], 0.5));
    let other = graph_material([0.0, 0.0, 0.0, 1.0], ALPHA_BLEND, graph([0.7, 0.2, 0.4], 0.5));
    let mut renderer = FrameRenderer::new();
    renderer.set_async_material_graphs(true);
    assert_eq!(
        renderer.material_graph_readiness(&backdrop_material()),
        GraphReadiness::NoGraph
    );
    assert!(renderer.graph_ready(&backdrop_material()), "nothing to wait for");
    assert_eq!(
        renderer.material_graph_readiness(&film),
        GraphReadiness::NotRequested
    );
    assert!(!renderer.graph_ready(&film));
    let meshes = || {
        vec![
            mesh(1, &back, &back_mat, ShadowCast::All),
            mesh(2, &pane, &film, ShadowCast::All),
        ]
    };
    renderer
        .render_offscreen(&device, &wall_scene(meshes()))
        .expect("first frame");
    // Queued by the frame; a fast worker may already have finished it.
    let state = renderer.material_graph_readiness(&film);
    assert!(
        matches!(state, GraphReadiness::Pending | GraphReadiness::Ready),
        "after the first frame: {state:?}"
    );
    // A graph no frame has drawn is not asked for by the query.
    assert_eq!(
        renderer.material_graph_readiness(&other),
        GraphReadiness::NotRequested
    );
    renderer.settle_material_graphs();
    assert_eq!(renderer.material_graph_readiness(&film), GraphReadiness::Ready);
    assert!(renderer.graph_ready(&film));
    assert_eq!(
        renderer.material_graph_readiness(&other),
        GraphReadiness::NotRequested
    );
    assert_eq!(GraphReadiness::NotRequested.name(), "not_requested");
}

/// Mean linear radiance at the image centre (the floor under the pane), on `renderer`.
fn floor_centre(renderer: &mut FrameRenderer, device: &RenderDevice, scene: &FrameScene<'_>) -> [f32; 3] {
    renderer.request_hdr_capture();
    renderer.render_offscreen(device, scene).expect("frame");
    let hdr = renderer
        .take_hdr_capture(device)
        .expect("readback")
        .expect("the post stack ran");
    let (w, h) = (96u32, 64u32);
    let mut sum = [0.0f32; 3];
    for y in h / 2 - 2..=h / 2 + 2 {
        for x in w / 2 - 2..=w / 2 + 2 {
            let c = hdr.rgb[(y * w + x) as usize];
            for i in 0..3 {
                sum[i] += c[i] / 25.0;
            }
        }
    }
    sum
}

/// Floor at y = 0 seen from below the pane's height, sun almost straight down.
fn shadow_scene<'a>(meshes: Vec<FrameMesh<'a>>, post: &'a PostSettings) -> FrameScene<'a> {
    FrameScene {
        width: 96,
        height: 64,
        eye: [0.0, 0.9, 3.0],
        target: [0.0, 0.0, 0.0],
        fov_y: 0.8,
        near: 0.1,
        far: 40.0,
        depth_prepass: false,
        directional_shadows: true,
        ibl: false,
        exposure_ev: 12.0,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(post),
        fog: regia_render::FogSettings::default(),
        directional: DirectionalLightUniform::new([0.02, -1.0, 0.01], [1.0; 3], 50_000.0),
        local_lights: &[],
        quality: FrameQuality::LAB,
        meshes,
    }
}

/// The translucent sun shadow reads `base_color.a`, so the host keeps a graph film's base
/// alpha at 1: the ready pane shades the floor. While its set builds the pane is left out, so
/// it casts nothing (and no black placeholder shadow either).
#[test]
fn a_ready_blended_graph_pane_casts_its_translucent_shadow() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = device() else { return };
    let post = PostSettings {
        enabled: true,
        bloom: false,
        auto_exposure: false,
        taa: false,
        exposure_ev: 12.0,
        ..PostSettings::default()
    };
    let floor = square(6.0, 0.0);
    let floor_mat = LabMaterial {
        base_color: [0.8, 0.8, 0.8, 1.0],
        roughness: 1.0,
        ..LabMaterial::default()
    };
    let pane = square(1.5, 1.0);
    let film = graph_material([0.0, 0.0, 0.0, 1.0], ALPHA_BLEND, graph([0.9, 0.9, 0.9], 0.5));
    let open = floor_centre(
        &mut FrameRenderer::new(),
        &device,
        &shadow_scene(vec![mesh(1, &floor, &floor_mat, ShadowCast::All)], &post),
    );
    assert!(open[1] > 0.0, "the floor is sunlit: {open:?}");
    let meshes = || {
        vec![
            mesh(1, &floor, &floor_mat, ShadowCast::All),
            mesh(2, &pane, &film, ShadowCast::All),
        ]
    };
    let mut renderer = FrameRenderer::new();
    renderer.set_async_material_graphs(true);
    let pending = floor_centre(&mut renderer, &device, &shadow_scene(meshes(), &post));
    renderer.settle_material_graphs();
    let ready = floor_centre(&mut renderer, &device, &shadow_scene(meshes(), &post));
    for c in 0..3 {
        assert!(
            (pending[c] / open[c] - 1.0).abs() < 0.02,
            "the pending pane casts nothing: floor {pending:?}, open {open:?}"
        );
        assert!(
            ready[c] / open[c] < 0.1,
            "the ready pane (base alpha 1) shades the floor: floor {ready:?}, open {open:?}"
        );
    }
}
