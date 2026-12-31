// SPDX-License-Identifier: MPL-2.0
//! Outline-shaped lakes and dedicated water GPU timestamp pass integration tests (ADR-11579).
//!
//! 1. Renders a concave L-shaped outline lake with an island hole from overhead and verifies the
//!    rendered pixels match the outline: wet arms show water, while the concave bay (inside the
//!    AABB, outside the outline) and the island hole show the bare ground underneath.
//! 2. Verifies the water draws inside its own GPU-timed render pass on both HDR (`translucent_hdr`)
//!    and LDR (`translucent_layers`) frames, reporting `GpuTimings::water_ms`, `passes()`,
//!    `node_passes()`, `stamps()` (with `in_owner == true`), and `report()`, and writes zero
//!    water stamps when water is disabled.
//! 3. Includes an `#[ignore]` 1080p benchmark (`water_pass_gpu_ms_5080_bench`) to measure the
//!    water pass GPU time on hardware (RTX 5080).

use regia_core::glam::{Mat4, Vec3};
use regia_render::{
    DirectionalLightUniform, FogSettings, FrameMesh, FrameQuality, FrameRenderer, FrameScene, LabMaterial,
    LabVertex, PostSettings, RenderDevice, RenderProfile, RenderProfilePreset, ShadowCast,
};
use regia_terrain::{WaterBody, WaterClock, WaterLook, WaterRenderer, WaterTier};

const W: u32 = 256;
const H: u32 = 256;
/// The water pairs in the frame's timestamp layout: they follow the canopy medium stamps (49..52) and the
/// temporal split (52..54).
const WATER_HDR_STAMPS: std::ops::Range<u32> = 54..56;
const WATER_LDR_STAMPS: std::ops::Range<u32> = 56..58;
/// The pair of a frame's second interleaved water run: the first one after the fixed layout.
const EXTRA_WATER_STAMPS: std::ops::Range<u32> = 72..74;

static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn shared_device() -> RenderDevice {
    match RenderDevice::shared_headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    }
}

/// Concave L-shaped lake in `[-6, 6] × [-6, 6]` with `[0, 6] × [0, 6]` cut out as a concave bay
/// and a square island hole at `[-4.5, -1.5] × [-4.5, -1.5]`.
fn l_lake_with_island() -> WaterBody {
    let outer = vec![
        [-6.0, -6.0],
        [6.0, -6.0],
        [6.0, 0.0],
        [0.0, 0.0],
        [0.0, 6.0],
        [-6.0, 6.0],
    ];
    let island = vec![[-4.5, -4.5], [-1.5, -4.5], [-1.5, -1.5], [-4.5, -1.5]];
    let mut look = WaterLook::lake();
    // Strong opaque-ish turquoise-blue absorption/scatter so water pixels contrast unmistakably
    // against the bright warm sandy ground below.
    look.absorption = [2.4, 0.5, 0.35];
    look.scattering = 1.4;
    look.scatter_color = [0.05, 0.32, 0.55];
    WaterBody::outline_with_holes(0.0, outer, vec![island], look)
}

fn ground_mesh() -> (Vec<LabVertex>, Vec<u32>) {
    let y = -2.0;
    let s = 14.0;
    let vertices = vec![
        LabVertex::from_pos_normal_uv([-s, y, -s], [0.0, 1.0, 0.0], [0.0, 0.0]),
        LabVertex::from_pos_normal_uv([s, y, -s], [0.0, 1.0, 0.0], [1.0, 0.0]),
        LabVertex::from_pos_normal_uv([s, y, s], [0.0, 1.0, 0.0], [1.0, 1.0]),
        LabVertex::from_pos_normal_uv([-s, y, s], [0.0, 1.0, 0.0], [0.0, 1.0]),
    ];
    let indices = vec![0, 2, 1, 0, 3, 2];
    (vertices, indices)
}

struct OverheadScene {
    verts: Vec<LabVertex>,
    indices: Vec<u32>,
    mat: LabMaterial,
    post: PostSettings,
}

impl OverheadScene {
    fn new() -> Self {
        let (verts, indices) = ground_mesh();
        Self {
            verts,
            indices,
            mat: LabMaterial {
                base_color: [0.82, 0.68, 0.44, 1.0],
                roughness: 0.9,
                ..LabMaterial::default()
            },
            post: PostSettings {
                auto_exposure: false,
                exposure_ev: 14.0,
                bloom: false,
                taa: false,
                ..PostSettings::golden_deterministic()
            },
        }
    }

    fn frame(&self, width: u32, height: u32, with_post: bool) -> FrameScene<'_> {
        let profile = RenderProfile::from_preset(RenderProfilePreset::DesktopHigh);
        let mut quality = FrameQuality::from_profile(&profile);
        quality.msaa_samples = 1;
        quality.screen_space_refraction = false;
        // `project_pixel` uses `fov_y` as given: Desktop High's Hor+ would widen it on this
        // square target and move every sample point.
        quality.horizontal_plus = false;
        if !with_post {
            // A display-referred frame: TAAU (Desktop High) makes the frame linear HDR even
            // without a post stack, and a scaled frame tonemaps through it too.
            quality.taau = false;
            quality.render_scale_permille = 1000;
            quality.upscale_quality = None;
        }
        FrameScene {
            width,
            height,
            // Slightly off-vertical eye so look_at has a clean non-degenerate up axis.
            eye: [0.0, 18.0, 0.01],
            target: [0.0, 0.0, 0.0],
            fov_y: 0.8,
            near: 0.2,
            far: 100.0,
            depth_prepass: true,
            directional_shadows: true,
            ibl: true,
            exposure_ev: 14.0,
            ambient_lux: 20_000.0,
            double_sided: false,
            post: with_post.then_some(&self.post),
            fog: FogSettings::default(),
            directional: DirectionalLightUniform::new([0.2, -0.9, -0.3], [1.0, 0.98, 0.94], 100_000.0),
            local_lights: &[],
            quality,
            meshes: vec![FrameMesh {
                is_static: false,
                mesh_key: 1,
                material_key: 1,
                object_key: 1,
                vertices: &self.verts,
                indices: &self.indices,
                material: &self.mat,
                model: Mat4::IDENTITY.to_cols_array_2d(),
                joints: &[],
                receiver_layer: 0,
                shadow: ShadowCast::Off,
                uv1: &[],
                lod_dither: 0.0,
            }],
        }
    }
}

/// Projects world `(x, y, z)` to pixel `(px, py)` for the overhead camera in `OverheadScene`.
fn project_pixel(world: [f32; 3], width: u32, height: u32) -> (u32, u32) {
    let view = regia_render::view_math::look_at_view(Vec3::new(0.0, 18.0, 0.01), Vec3::ZERO, Vec3::Y);
    let proj = regia_core::glam::camera::rh::proj::directx::perspective(
        0.8,
        width as f32 / height as f32,
        0.2,
        100.0,
    );
    let clip = proj * view * Vec3::from_array(world).extend(1.0);
    let ndc = clip.truncate() / clip.w;
    let px = ((ndc.x * 0.5 + 0.5) * width as f32).clamp(0.0, (width - 1) as f32) as u32;
    let py = ((0.5 - ndc.y * 0.5) * height as f32).clamp(0.0, (height - 1) as f32) as u32;
    (px, py)
}

fn pixel_rgb(pixels: &[u8], width: u32, px: u32, py: u32) -> [u8; 3] {
    let i = ((py * width + px) * 4) as usize;
    [pixels[i], pixels[i + 1], pixels[i + 2]]
}

fn max_channel_diff(a: [u8; 3], b: [u8; 3]) -> u8 {
    a[0].abs_diff(b[0])
        .max(a[1].abs_diff(b[1]))
        .max(a[2].abs_diff(b[2]))
}

#[test]
fn outline_lake_renders_matching_concave_shape_and_island_hole() {
    let _guard = SERIAL_GPU.lock().unwrap_or_else(|e| e.into_inner());
    let device = shared_device();
    let scene = OverheadScene::new();

    // Baseline render without water.
    let mut renderer_bare = FrameRenderer::new();
    let bare = renderer_bare
        .render_offscreen(&device, &scene.frame(W, H, true))
        .expect("bare frame")
        .pixels;

    // Render with the concave L-shaped outline lake + island hole.
    let lake = l_lake_with_island();
    let water = WaterRenderer::new(&device);
    water.set_tier(WaterTier::High);
    water.set_clock(WaterClock::default());
    water.set_bodies(&[&lake]);
    let mut renderer_lake = FrameRenderer::new();
    renderer_lake.set_translucent_layers(vec![water.layer()]);
    let with_water = renderer_lake
        .render_offscreen(&device, &scene.frame(W, H, true))
        .expect("water frame")
        .pixels;

    // Sample wet arms, concave bay (dry!), and island hole (dry!).
    let wet_arm_a = project_pixel([-3.0, 0.0, 3.0], W, H);
    let wet_arm_b = project_pixel([3.0, 0.0, -3.0], W, H);
    let concave_bay = project_pixel([3.0, -2.0, 3.0], W, H);
    let island_hole = project_pixel([-3.0, -2.0, -3.0], W, H);

    let diff_wet_a = max_channel_diff(
        pixel_rgb(&bare, W, wet_arm_a.0, wet_arm_a.1),
        pixel_rgb(&with_water, W, wet_arm_a.0, wet_arm_a.1),
    );
    let diff_wet_b = max_channel_diff(
        pixel_rgb(&bare, W, wet_arm_b.0, wet_arm_b.1),
        pixel_rgb(&with_water, W, wet_arm_b.0, wet_arm_b.1),
    );
    let diff_bay = max_channel_diff(
        pixel_rgb(&bare, W, concave_bay.0, concave_bay.1),
        pixel_rgb(&with_water, W, concave_bay.0, concave_bay.1),
    );
    let diff_island = max_channel_diff(
        pixel_rgb(&bare, W, island_hole.0, island_hole.1),
        pixel_rgb(&with_water, W, island_hole.0, island_hole.1),
    );

    assert!(
        diff_wet_a >= 25,
        "wet arm A must render water (diff={diff_wet_a}, bare={:?}, water={:?})",
        pixel_rgb(&bare, W, wet_arm_a.0, wet_arm_a.1),
        pixel_rgb(&with_water, W, wet_arm_a.0, wet_arm_a.1),
    );
    assert!(
        diff_wet_b >= 25,
        "wet arm B must render water (diff={diff_wet_b}, bare={:?}, water={:?})",
        pixel_rgb(&bare, W, wet_arm_b.0, wet_arm_b.1),
        pixel_rgb(&with_water, W, wet_arm_b.0, wet_arm_b.1),
    );
    assert!(
        diff_bay <= 2,
        "concave bay outside outline must remain bare ground (diff={diff_bay}, bare={:?}, water={:?})",
        pixel_rgb(&bare, W, concave_bay.0, concave_bay.1),
        pixel_rgb(&with_water, W, concave_bay.0, concave_bay.1),
    );
    assert!(
        diff_island <= 2,
        "island hole must remain bare ground (diff={diff_island}, bare={:?}, water={:?})",
        pixel_rgb(&bare, W, island_hole.0, island_hole.1),
        pixel_rgb(&with_water, W, island_hole.0, island_hole.1),
    );
}

#[test]
fn water_pass_has_its_own_gpu_timestamps_in_hdr_and_ldr_frames() {
    let _guard = SERIAL_GPU.lock().unwrap_or_else(|e| e.into_inner());
    let device = shared_device();
    let scene = OverheadScene::new();
    let lake = l_lake_with_island();
    let water = WaterRenderer::new(&device);
    water.set_tier(WaterTier::High);
    water.set_clock(WaterClock::default());
    water.set_bodies(&[&lake]);

    let mut renderer = FrameRenderer::new();
    renderer.set_gpu_timing(&device, true);
    renderer.set_translucent_layers(vec![water.layer()]);

    // 1. HDR frame (post stack enabled -> water runs inside translucent_hdr).
    for _ in 0..4 {
        renderer
            .render_offscreen(&device, &scene.frame(W, H, true))
            .expect("hdr frame");
    }
    let hdr_gpu = renderer.gpu_timings();
    if !device.capabilities.timestamp_mode.is_timed() {
        eprintln!(
            "SKIPPED TIMESTAMPS: {} has no TIMESTAMP_QUERY",
            device.capabilities.adapter_name
        );
        assert_eq!(hdr_gpu.water_ms, 0.0);
        return;
    }

    let hdr_stamps: Vec<u32> = hdr_gpu
        .stamps()
        .iter()
        .filter(|s| WATER_HDR_STAMPS.contains(&s.query) || WATER_LDR_STAMPS.contains(&s.query))
        .map(|s| {
            assert!(s.in_owner, "water stamp outside owner: {s:?}");
            s.query
        })
        .collect();
    assert_eq!(
        hdr_stamps,
        WATER_HDR_STAMPS.collect::<Vec<_>>(),
        "HDR water frame writes only the HDR water stamps 54..56: {:?}",
        hdr_gpu.stamps()
    );
    let hdr_nodes = hdr_gpu.node_passes();
    let w_idx = hdr_nodes
        .iter()
        .position(|p| p.pass == "water")
        .expect("water in node_passes on HDR");
    let p_idx = hdr_nodes
        .iter()
        .position(|p| p.pass == "post")
        .expect("post in node_passes on HDR");
    assert_eq!(hdr_nodes[w_idx].node, "translucent_hdr");
    assert!(w_idx < p_idx, "HDR water sits before post: {hdr_nodes:?}");
    assert!(
        hdr_gpu.water_ms > 0.0 && hdr_gpu.water_ms.is_finite(),
        "HDR water_ms must be positive: {}",
        hdr_gpu.water_ms
    );
    assert!(
        hdr_gpu
            .passes()
            .iter()
            .any(|(name, ms)| *name == "water" && *ms == hdr_gpu.water_ms),
        "GpuTimings::passes() must expose water"
    );
    assert!(
        hdr_gpu.report().contains("water "),
        "report: {}",
        hdr_gpu.report()
    );

    // 2. LDR frame (no post stack -> water runs inside translucent_layers).
    for _ in 0..4 {
        renderer
            .render_offscreen(&device, &scene.frame(W, H, false))
            .expect("ldr frame");
    }
    let ldr_gpu = renderer.gpu_timings();
    let ldr_stamps: Vec<u32> = ldr_gpu
        .stamps()
        .iter()
        .filter(|s| WATER_HDR_STAMPS.contains(&s.query) || WATER_LDR_STAMPS.contains(&s.query))
        .map(|s| {
            assert!(s.in_owner, "LDR water stamp outside owner: {s:?}");
            s.query
        })
        .collect();
    assert_eq!(
        ldr_stamps,
        WATER_LDR_STAMPS.collect::<Vec<_>>(),
        "LDR water frame writes only the LDR water stamps 56..58: {:?}",
        ldr_gpu.stamps()
    );
    let ldr_nodes = ldr_gpu.node_passes();
    let lw_idx = ldr_nodes
        .iter()
        .position(|p| p.pass == "water")
        .expect("water in node_passes on LDR");
    assert_eq!(ldr_nodes[lw_idx].node, "translucent_layers");
    assert!(
        ldr_gpu.water_ms > 0.0 && ldr_gpu.water_ms.is_finite(),
        "LDR water_ms must be positive: {}",
        ldr_gpu.water_ms
    );

    // 3. Disabled water writes no water stamps and reports 0 ms.
    water.set_enabled(false);
    for _ in 0..4 {
        renderer
            .render_offscreen(&device, &scene.frame(W, H, true))
            .expect("disabled water frame");
    }
    let off_gpu = renderer.gpu_timings();
    assert!(
        !off_gpu
            .stamps()
            .iter()
            .any(|s| WATER_HDR_STAMPS.contains(&s.query) || WATER_LDR_STAMPS.contains(&s.query)),
        "disabled water writes no water stamps"
    );
    assert_eq!(off_gpu.water_ms, 0.0);
    assert!(!off_gpu.node_passes().iter().any(|p| p.pass == "water"));
}

/// A display-pass layer that logs its decal and draw calls, in order.
struct LoggingLayer {
    name: &'static str,
    water: bool,
    log: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

impl LoggingLayer {
    fn note(&self, what: &str) {
        self.log
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(format!("{} {what}", self.name));
    }
}

impl regia_render::TranslucentLayer for LoggingLayer {
    fn simulate(
        &self,
        _depth: &wgpu::TextureView,
        _camera: &regia_render::LayerCamera,
        _encoder: &mut wgpu::CommandEncoder,
    ) {
    }
    fn draw(&self, _pass: &mut wgpu::RenderPass<'_>, _format: wgpu::TextureFormat) {
        self.note("draw");
    }
    fn draw_decals(&self, _pass: &mut wgpu::RenderPass<'_>, _format: wgpu::TextureFormat) {
        self.note("decals");
    }
    fn is_water_pass(&self) -> bool {
        self.water
    }
}

/// Splitting water into its own pass keeps the layer order and still draws every layer's decals
/// before the layer on a display frame, the water layer's included (ADR-11579).
#[test]
fn display_water_pass_keeps_layer_order_and_decals() {
    let _guard = SERIAL_GPU.lock().unwrap_or_else(|e| e.into_inner());
    let device = shared_device();
    let scene = OverheadScene::new();
    let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let layer = |name, water| -> std::sync::Arc<dyn regia_render::TranslucentLayer> {
        std::sync::Arc::new(LoggingLayer {
            name,
            water,
            log: log.clone(),
        })
    };
    let mut renderer = FrameRenderer::new();
    renderer.set_translucent_layers(vec![layer("a", false), layer("water", true), layer("b", false)]);
    renderer
        .render_offscreen(&device, &scene.frame(W, H, false))
        .expect("display frame");
    let calls = log.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert_eq!(
        calls,
        [
            "a decals",
            "a draw",
            "water decals",
            "water draw",
            "b decals",
            "b draw"
        ],
        "one display frame, layers in order, each layer's decals before its draw"
    );
}

/// Non-water translucent divider that participates in HDR when requested, forcing two
/// surrounding `WaterRenderer` layers into separate interleaved `"water"` render passes.
struct InterleavingDivider {
    hdr: bool,
}

impl regia_render::TranslucentLayer for InterleavingDivider {
    fn simulate(
        &self,
        _depth: &wgpu::TextureView,
        _camera: &regia_render::LayerCamera,
        _encoder: &mut wgpu::CommandEncoder,
    ) {
    }
    fn draw(&self, _pass: &mut wgpu::RenderPass<'_>, _format: wgpu::TextureFormat) {}
    fn participates_in_hdr(&self) -> bool {
        self.hdr
    }
    fn draw_hdr(&self, _pass: &mut wgpu::RenderPass<'_>, _format: wgpu::TextureFormat) {}
}

/// Producer-to-consumer regression for KIF-2446 / ADR-16620: two real `WaterRenderer` layers
/// separated by a non-water translucent layer stamp and sum both interleaved water runs in HDR
/// and LDR frames and publish the combined total to `WaterFrameStats::frame_gpu_ms`.
#[test]
fn kib_water_gpu_accounting_two_water_renderers_interleaved_report_to_stats() {
    let _guard = SERIAL_GPU.lock().unwrap_or_else(|e| e.into_inner());
    let device = shared_device();
    let scene = OverheadScene::new();
    let lake_a = l_lake_with_island();
    let lake_b = l_lake_with_island();

    let water_a = WaterRenderer::new(&device);
    water_a.set_tier(WaterTier::High);
    water_a.set_clock(WaterClock::default());
    water_a.set_bodies(&[&lake_a]);

    let water_b = WaterRenderer::new(&device);
    water_b.set_tier(WaterTier::High);
    water_b.set_clock(WaterClock::default());
    water_b.set_bodies(&[&lake_b]);

    let mut renderer = FrameRenderer::new();
    renderer.set_gpu_timing(&device, true);
    renderer.set_translucent_layers(vec![
        water_a.layer(),
        std::sync::Arc::new(InterleavingDivider { hdr: true }),
        water_b.layer(),
    ]);

    // 1. HDR frame: two interleaved water runs inside translucent_hdr.
    for _ in 0..4 {
        renderer
            .render_offscreen(&device, &scene.frame(W, H, true))
            .expect("hdr interleaved water frame");
    }
    let hdr_gpu = renderer.gpu_timings();
    water_a.set_frame_gpu_ms(hdr_gpu.water_ms);
    if !device.capabilities.timestamp_mode.is_timed() {
        assert_eq!(hdr_gpu.water_ms, 0.0);
        assert_eq!(water_a.stats().frame_gpu_ms, 0.0);
        return;
    }
    let hdr_water_stamps: Vec<u32> = hdr_gpu
        .stamps()
        .into_iter()
        .filter(|s| s.owner == "translucent_hdr")
        .map(|s| {
            assert!(s.in_owner, "HDR water stamp outside owner: {s:?}");
            s.query
        })
        .collect();
    assert_eq!(
        hdr_water_stamps,
        WATER_HDR_STAMPS.chain(EXTRA_WATER_STAMPS).collect::<Vec<_>>(),
        "two interleaved HDR WaterRenderer layers must stamp both runs: {:?}",
        hdr_gpu.stamps()
    );
    assert!(hdr_gpu.water_ms > 0.0 && hdr_gpu.water_ms.is_finite());
    assert_eq!(water_a.stats().frame_gpu_ms, hdr_gpu.water_ms);
    let hdr_water_node = hdr_gpu
        .node_passes()
        .into_iter()
        .find(|p| p.pass == "water")
        .expect("water in HDR node_passes");
    assert_eq!(hdr_water_node.node, "translucent_hdr");
    assert_eq!(hdr_water_node.ms, hdr_gpu.water_ms);

    // 2. LDR frame: two interleaved water runs inside translucent_layers.
    for _ in 0..4 {
        renderer
            .render_offscreen(&device, &scene.frame(W, H, false))
            .expect("ldr interleaved water frame");
    }
    let ldr_gpu = renderer.gpu_timings();
    water_a.set_frame_gpu_ms(ldr_gpu.water_ms);
    let ldr_water_stamps: Vec<u32> = ldr_gpu
        .stamps()
        .into_iter()
        .filter(|s| s.owner == "translucent_layers")
        .map(|s| {
            assert!(s.in_owner, "LDR water stamp outside owner: {s:?}");
            s.query
        })
        .collect();
    assert_eq!(
        ldr_water_stamps,
        WATER_LDR_STAMPS.chain(EXTRA_WATER_STAMPS).collect::<Vec<_>>(),
        "two interleaved LDR WaterRenderer layers must stamp both runs: {:?}",
        ldr_gpu.stamps()
    );
    assert!(ldr_gpu.water_ms > 0.0 && ldr_gpu.water_ms.is_finite());
    assert_eq!(water_a.stats().frame_gpu_ms, ldr_gpu.water_ms);
    let ldr_water_node = ldr_gpu
        .node_passes()
        .into_iter()
        .find(|p| p.pass == "water")
        .expect("water in LDR node_passes");
    assert_eq!(ldr_water_node.node, "translucent_layers");
    assert_eq!(ldr_water_node.ms, ldr_gpu.water_ms);

    // 3. Disabling the second water layer collapses back to one stamped run; disabling both
    //    writes zero water stamps and reports 0.0 ms.
    water_b.set_enabled(false);
    for _ in 0..4 {
        renderer
            .render_offscreen(&device, &scene.frame(W, H, true))
            .expect("single enabled water frame");
    }
    let one_gpu = renderer.gpu_timings();
    let one_stamps: Vec<u32> = one_gpu
        .stamps()
        .into_iter()
        .filter(|s| s.owner == "translucent_hdr" || s.owner == "translucent_layers")
        .map(|s| s.query)
        .collect();
    assert_eq!(one_stamps, WATER_HDR_STAMPS.collect::<Vec<_>>());
    assert!(one_gpu.water_ms > 0.0 && one_gpu.water_ms.is_finite());

    water_a.set_enabled(false);
    for _ in 0..4 {
        renderer
            .render_offscreen(&device, &scene.frame(W, H, true))
            .expect("all water disabled frame");
    }
    let zero_gpu = renderer.gpu_timings();
    water_a.set_frame_gpu_ms(zero_gpu.water_ms);
    assert_eq!(zero_gpu.water_ms, 0.0);
    assert_eq!(water_a.stats().frame_gpu_ms, 0.0);
    assert!(!zero_gpu.node_passes().iter().any(|p| p.pass == "water"));
    assert!(
        !zero_gpu
            .stamps()
            .iter()
            .any(|s| s.owner == "translucent_hdr" || s.owner == "translucent_layers")
    );
}

/// Hardware benchmark for the dedicated water GPU timestamp pass (run on RTX 5080):
/// `cargo test -p regia_terrain --test water_outline_and_pass_timing -- --ignored --nocapture water_pass_gpu_ms_5080_bench`
#[test]
#[ignore]
fn water_pass_gpu_ms_5080_bench() {
    let _guard = SERIAL_GPU.lock().unwrap_or_else(|e| e.into_inner());
    let device = shared_device();
    assert!(
        device.capabilities.timestamp_mode.is_timed(),
        "adapter {} has no TIMESTAMP_QUERY",
        device.capabilities.adapter_name
    );
    let scene = OverheadScene::new();
    let lake = l_lake_with_island();
    let water = WaterRenderer::new(&device);
    water.set_tier(WaterTier::High);
    water.set_clock(WaterClock::default());
    water.set_bodies(&[&lake]);

    let mut renderer = FrameRenderer::new();
    renderer.set_gpu_timing(&device, true);
    renderer.set_translucent_layers(vec![water.layer()]);

    let (bw, bh) = (1920u32, 1080u32);
    for tick in 0..8u64 {
        water.set_clock(WaterClock {
            tick,
            ..WaterClock::default()
        });
        renderer
            .render_offscreen(&device, &scene.frame(bw, bh, true))
            .expect("warmup");
    }
    let mut water_samples = Vec::with_capacity(64);
    let mut post_samples = Vec::with_capacity(64);
    let mut frame_samples = Vec::with_capacity(64);
    for tick in 8..72u64 {
        water.set_clock(WaterClock {
            tick,
            ..WaterClock::default()
        });
        renderer
            .render_offscreen(&device, &scene.frame(bw, bh, true))
            .expect("bench frame");
        let gpu = renderer.gpu_timings();
        water_samples.push(gpu.water_ms);
        post_samples.push(gpu.post_ms);
        frame_samples.push(gpu.frame_ms);
    }
    let stats = |mut v: Vec<f32>| -> (f32, f32, f32) {
        v.sort_by(f32::total_cmp);
        (v[v.len() / 2], v[0], v[v.len() - 1])
    };
    let (w_med, w_min, w_max) = stats(water_samples);
    let (p_med, _, _) = stats(post_samples);
    let (f_med, _, _) = stats(frame_samples);
    println!(
        "water_pass_gpu_ms_5080_bench adapter=\"{}\" backend={:?} res={}x{} frames=64 \
         water_ms_median={w_med:.4} water_ms_min={w_min:.4} water_ms_max={w_max:.4} \
         post_ms_median={p_med:.4} frame_ms_median={f_med:.4}",
        device.capabilities.adapter_name, device.capabilities.backend, bw, bh
    );
    assert!(w_med > 0.0 && w_med.is_finite());
    assert!(w_med <= p_med + 0.05);
}
