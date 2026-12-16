// SPDX-License-Identifier: MPL-2.0
//! KI-GI-002 / ADR-14739 integration coverage:
//! - Storage-capable devices pack and shade > 160 opted-in far-band occluder proxies without
//!   dropping past the 128-entry uniform cap, with CPU/GPU shade agreement past slot 128.
//! - Forced-low-limit devices (`MinspecProfile::Mobile`, 8 storage buffers/stage) retain the
//!   128-entry uniform fallback, render without validation errors, and report `Uniform` / 128.
//! - Host budgets clamp the storage backend cleanly and report accurate diagnostics.

use regia_core::glam::Vec3;
use regia_render::{
    DEFAULT_FAR_OCCLUDER_BUDGET, DirectionalLightUniform, FrameMesh, FrameQuality, FrameRenderer, FrameScene,
    FrameTarget, LabMaterial, LabVertex, MAX_FAR_MESH_OCCLUDERS, MAX_MESH_OCCLUDERS, MeshOccluder,
    MinspecProfile, OccluderFarBackend, OutdoorParams, PostSettings, RenderDevice, far_band_shade_with_far,
};

const W: u32 = 96;
const H: u32 = 64;

/// Serializes the tests that open their own headless device: concurrent device create-and-drop in one
/// process live-locks some drivers (ADR-1439).
static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn far_hull(x: f32, z: f32, half: [f32; 3]) -> MeshOccluder {
    MeshOccluder {
        center: [x, half[1], z],
        axes: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
        half_extents: half,
        albedo: [0.35, 0.35, 0.35],
        ground_y: 0.0,
        far_band: true,
    }
}

fn ground_quad(center_x: f32, center_z: f32, half: f32) -> (Vec<LabVertex>, Vec<u32>) {
    let v = |x: f32, z: f32| LabVertex {
        position: [x, 0.0, z],
        normal: [0.0, 1.0, 0.0],
        tangent: [1.0, 0.0, 0.0, 1.0],
        uv: [0.0, 0.0],
        color: [1.0, 1.0, 1.0, 1.0],
        joints: [0; 4],
        weights: [0.0; 4],
    };
    (
        vec![
            v(center_x - half, center_z - half),
            v(center_x + half, center_z - half),
            v(center_x + half, center_z + half),
            v(center_x - half, center_z + half),
        ],
        vec![0, 2, 1, 0, 3, 2],
    )
}

fn center_luma(pixels: &[u8]) -> f32 {
    let px = ((H / 2) * W + (W / 2)) as usize * 4;
    0.2126 * f32::from(pixels[px]) + 0.7152 * f32::from(pixels[px + 1]) + 0.0722 * f32::from(pixels[px + 2])
}

/// Builds 200 opted-in proxies ranked by distance from the origin: 199 closer ones in a grid at
/// `x in [-42, 42], z in [-101, -10]` plus the 200th at `(120, 0, -180)` — both furthest from the
/// eye (rank 199) and strictly largest X so after X-sorting it lands at storage slot 167 (>= 128),
/// strictly past the 128-entry uniform cap.
fn two_hundred_proxies() -> Vec<MeshOccluder> {
    let mut proxies: Vec<MeshOccluder> = (0..199)
        .map(|k| {
            let col = (k % 15) as f32 - 7.0;
            let row = (k / 15) as f32;
            far_hull(col * 6.0, -10.0 - row * 7.0, [2.0, 1.0, 1.5])
        })
        .collect();
    proxies.push(far_hull(120.0, -180.0, [14.0, 3.0, 14.0]));
    proxies
}

fn render_patch(device: &RenderDevice, renderer: &mut FrameRenderer, proxies: Vec<MeshOccluder>) -> Vec<u8> {
    let (verts, idx) = ground_quad(120.0, -180.0, 30.0);
    let material = LabMaterial {
        base_color: [0.8, 0.8, 0.8, 1.0],
        roughness: 0.95,
        metallic: 0.0,
        ..LabMaterial::default()
    };
    let mut quality = FrameQuality::LAB;
    quality.physical_atmosphere = true;
    // Low sun (~14 deg) with pinned exposure so sky hemisphere IBL is strong and mid-tone.
    let directional = DirectionalLightUniform {
        direction: [0.0, -0.25, -0.9682],
        _pad_dir: 0,
        color: [1.0, 1.0, 1.0],
        illuminance: 20_000.0,
    };
    let post = PostSettings {
        enabled: true,
        bloom: false,
        auto_exposure: false,
        exposure_ev: 12.5,
        ..PostSettings::default()
    };
    let mesh = FrameMesh {
        mesh_key: 1,
        material_key: 1,
        object_key: 1,
        vertices: &verts,
        indices: &idx,
        uv1: &[],
        material: &material,
        model: regia_core::glam::Mat4::IDENTITY.to_cols_array_2d(),
        joints: &[],
        receiver_layer: 0,
        shadow: regia_render::ShadowCast::Off,
        lod_dither: 0.0,
        is_static: true,
    };
    let scene = FrameScene {
        width: W,
        height: H,
        eye: [0.0, 12.0, 0.0],
        target: [120.0, 0.0, -180.0],
        fov_y: 0.14,
        near: 0.5,
        far: 500.0,
        depth_prepass: false,
        directional_shadows: false,
        ibl: true,
        exposure_ev: 12.5,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(&post),
        fog: regia_render::FogSettings::default(),
        directional,
        local_lights: &[],
        quality,
        meshes: vec![mesh],
    };

    renderer.set_outdoor(OutdoorParams::default());
    renderer.set_mesh_occluders(proxies);
    let out = renderer
        .render_offscreen(device, &scene)
        .expect("render offscreen");
    device.wait_idle().expect("wait idle");
    out.pixels
}

#[test]
fn storage_capable_device_packs_and_shades_more_than_160_far_band_occluders() {
    let _gpu = serial();
    let device = RenderDevice::headless().expect("headless adapter");
    assert!(
        regia_render::far_occluder_storage_supported(&device.device.limits()),
        "headless desktop adapter must support far-band storage"
    );
    let proxies = two_hundred_proxies();
    let without_last = proxies[..199].to_vec();

    let mut renderer = FrameRenderer::new();
    let pixels_without = render_patch(&device, &mut renderer, without_last);
    let pixels_with = render_patch(&device, &mut renderer, proxies.clone());

    let bands = renderer.mesh_occluder_bands();
    let diag = renderer.mesh_occluder_far_diagnostics();
    assert_eq!(diag.backend, OccluderFarBackend::Storage);
    assert_eq!(diag.host_budget, DEFAULT_FAR_OCCLUDER_BUDGET);
    assert!(diag.capacity >= 200, "expected capacity >= 200, got {diag:?}");
    assert_eq!(bands.near, MAX_MESH_OCCLUDERS);
    assert_eq!(bands.far, 200 - MAX_MESH_OCCLUDERS);
    assert_eq!(bands.dropped, 0);
    assert_eq!(renderer.mesh_occluder_far_band().len(), 200 - MAX_MESH_OCCLUDERS);
    assert_eq!(renderer.mesh_occluder_far_band().blobs[167].geom[0], 120.0);

    // CPU mirror agrees that proxy #200 (sorted index 167) darkens the ground under (120, 0, -180).
    let (block, far_band) = regia_render::MeshOccluderBlock::build_with_far_band(
        &proxies,
        &regia_render::OccluderLighting {
            toward_sun: [0.0, 0.05, 0.9987],
            sun: [200.0; 3],
            sky_ambient: [[100.0; 3], [20.0; 3]],
            fill: None,
            eye: [0.0, 12.0, 0.0],
        },
        diag.capacity,
    );
    let cpu_vis = far_band_shade_with_far(&block, Some(&far_band), Vec3::new(120.0, 0.0, -180.0), Vec3::Y);
    assert!(
        cpu_vis < 0.3,
        "CPU mirror expects strong contact darkening: {cpu_vis}"
    );

    // GPU pixel under proxy #200 is strictly darker with 200 proxies than with 199.
    let luma_without = center_luma(&pixels_without);
    let luma_with = center_luma(&pixels_with);
    assert!(
        luma_without > 20.0,
        "reference ground patch should be visibly lit: {luma_without}"
    );
    assert!(
        luma_with + 1.0 < luma_without,
        "proxy past uniform slot 128 must darken GPU output: with={luma_with}, without={luma_without}"
    );
}

#[test]
fn forced_low_limit_device_uses_uniform_fallback_and_reports_128_cap() {
    let _gpu = serial();
    let device =
        RenderDevice::headless_with_profile(MinspecProfile::Mobile).expect("mobile-limited headless adapter");
    assert!(
        !regia_render::far_occluder_storage_supported(&device.device.limits()),
        "Mobile profile (8 storage buffers/stage) must select uniform fallback"
    );
    let proxies = two_hundred_proxies();
    let without_last = proxies[..199].to_vec();

    let mut renderer = FrameRenderer::new();
    let pixels_without = render_patch(&device, &mut renderer, without_last);
    let pixels_with = render_patch(&device, &mut renderer, proxies);

    let bands = renderer.mesh_occluder_bands();
    let diag = renderer.mesh_occluder_far_diagnostics();
    assert_eq!(diag.backend, OccluderFarBackend::Uniform);
    assert_eq!(diag.capacity, MAX_FAR_MESH_OCCLUDERS);
    assert_eq!(bands.near, MAX_MESH_OCCLUDERS);
    assert_eq!(bands.far, MAX_FAR_MESH_OCCLUDERS);
    assert_eq!(bands.dropped, 200 - MAX_MESH_OCCLUDERS - MAX_FAR_MESH_OCCLUDERS);
    // Proxy #200 is past the 128-entry uniform fallback, so removing it does not change pixels.
    assert_eq!(
        center_luma(&pixels_with),
        center_luma(&pixels_without),
        "uniform fallback drops proxy #200 deterministically"
    );
}

#[test]
fn host_budget_clamps_storage_far_band_capacity() {
    let _gpu = serial();
    let device = RenderDevice::headless().expect("headless adapter");
    let proxies = two_hundred_proxies();
    let mut renderer = FrameRenderer::new();
    renderer.set_far_occluder_budget(150);

    let texture = device.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("budget test"),
        size: wgpu::Extent3d {
            width: W,
            height: H,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    let frame = regia_render::pipeline_warm::canonical_frame();
    let mut scene = frame.frame_scene(0, W, H);
    scene.quality.physical_atmosphere = true;
    scene.ibl = true;
    renderer.set_outdoor(OutdoorParams::default());
    renderer.set_mesh_occluders(proxies);
    let target = FrameTarget::full(&view, wgpu::TextureFormat::Rgba8Unorm, W, H).with_color(Some(&texture));
    renderer.render_into(&device, &scene, target).expect("render");
    device.wait_idle().expect("wait idle");

    let diag = renderer.mesh_occluder_far_diagnostics();
    let bands = renderer.mesh_occluder_bands();
    assert_eq!(diag.backend, OccluderFarBackend::Storage);
    assert_eq!(diag.host_budget, 150);
    assert_eq!(diag.capacity, 150);
    assert_eq!(bands.near, MAX_MESH_OCCLUDERS);
    assert_eq!(bands.far, 150);
    assert_eq!(bands.dropped, 200 - MAX_MESH_OCCLUDERS - 150);
}
