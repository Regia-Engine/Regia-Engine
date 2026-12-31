// SPDX-License-Identifier: MPL-2.0
//! Extra directional lights in water caustics and the volumetric shaft march (ADR-15783):
//! - Bound extra directional lights contribute shadowed caustics on the bed (above water) and
//!   underwater scene, and shadowed volumetric light shafts both underwater and from above.
//! - With no extra light bound, the output is byte-identical and does no added tile/shaft work.
//! - `FrameRenderer` forwards active extra directional lights (`set_lights_views`) automatically.
//!
//! No golden image: every check compares frames or shaft readbacks within the same run.

mod water_scene;

use regia_core::glam::{Mat4, Vec2, Vec3, Vec4};
use regia_render::{
    DirectionalLightUniform, EngineLights, FrameRenderer, LayerCamera, LayerLightShadows, LightsViews,
    MAX_EXTRA_DIRECTIONAL, RenderDevice,
};
use regia_terrain::water_body::receive::ExtraLightTile;
use regia_terrain::{WaterBody, WaterCaustics, WaterClock, WaterLook, WaterRenderer, WaterTier};
use water_scene::{Camera, STUDIO_SKY, StreamScene, frame, post, stream_scene};

const W: u32 = 192;
const H: u32 = 108;
const SUN: [f32; 3] = [0.35, -0.65, -0.55];
/// Extra directional light travelling down and across from the left.
const EXTRA: [f32; 3] = [-0.35, -0.88, 0.32];
const LEVEL: f32 = 0.0;
const TICK: u64 = 600;

static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn device() -> RenderDevice {
    match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    }
}

/// One orthographic tile covering the whole scene (`x, z in [-200, 200]`, depth `0.5 - y / 400`).
fn scene_tile() -> ExtraLightTile {
    ExtraLightTile {
        view_proj: [
            [1.0 / 200.0, 0.0, 0.0, 0.0],
            [0.0, 0.0, -1.0 / 400.0, 0.0],
            [0.0, -1.0 / 200.0, 0.0, 0.0],
            [0.0, 0.0, 0.5, 1.0],
        ],
        uv: [1.0, 1.0, 0.0, 0.0],
        bias: [0.01, 1.0 / 400.0, 0.0, 0.0],
    }
}

fn fake_lights(device: &RenderDevice, tile: ExtraLightTile, depth: f32) -> EngineLights {
    let d = &device.device;
    let atlas = d.create_texture(&wgpu::TextureDescriptor {
        label: Some("extra caustics fake atlas"),
        size: wgpu::Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::R32Float,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    device.queue.write_texture(
        atlas.as_image_copy(),
        &depth.to_le_bytes(),
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(4),
            rows_per_image: Some(1),
        },
        wgpu::Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 1,
        },
    );
    let view = atlas.create_view(&wgpu::TextureViewDescriptor::default());
    let mut lights = EngineLights::stand_in(d, view);
    let tiles = d.create_buffer(&wgpu::BufferDescriptor {
        label: Some("extra caustics fake tiles"),
        size: size_of::<ExtraLightTile>() as u64,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    device.queue.write_buffer(&tiles, 0, bytemuck::bytes_of(&tile));
    lights.tiles = tiles;
    lights
}

fn extra_rows(code: f32) -> [[f32; 4]; 2 * MAX_EXTRA_DIRECTIONAL] {
    let mut rows = [[0.0; 4]; 2 * MAX_EXTRA_DIRECTIONAL];
    rows[0] = [EXTRA[0], EXTRA[1], EXTRA[2], 1.0];
    rows[1] = [90_000.0, 80_000.0, 70_000.0, code];
    rows
}

fn clear_caustic_plane(level: f32, shafts_from_above: bool) -> WaterBody {
    let mut look = WaterLook::ocean();
    look.absorption = [0.12, 0.04, 0.03];
    look.scattering = 0.2;
    look.ripple_scale = 1.5;
    look.caustics = WaterCaustics {
        enabled: true,
        strength: 2.5,
        shaft_steps: 12,
        shafts_from_above,
        ..WaterCaustics::default()
    };
    WaterBody::plane([0.0, level, 0.0], [60.0, 60.0], look)
}

fn differing(a: &[u8], b: &[u8]) -> usize {
    a.as_chunks::<4>()
        .0
        .iter()
        .zip(b.as_chunks::<4>().0)
        .filter(|(p, q)| p != q)
        .count()
}

fn render_caustic_frame(
    device: &RenderDevice,
    scene: &StreamScene,
    body: &WaterBody,
    camera: Camera,
    sun_lux: f32,
    bind: Option<(&EngineLights, [[f32; 4]; 2 * MAX_EXTRA_DIRECTIONAL])>,
) -> Vec<u8> {
    let mut renderer = FrameRenderer::new();
    renderer.set_studio_sky(device, Some(STUDIO_SKY));
    let water = WaterRenderer::new(device);
    water.set_tier(WaterTier::High);
    water.set_underwater(true);
    water.set_clock(WaterClock {
        tick: TICK,
        ..WaterClock::default()
    });
    water.set_bodies(&[body]);
    water.set_ambient_lux(18_000.0);
    let layer = water.layer();
    if let Some((lights, rows)) = bind {
        layer.bind_light_shadows(Some(&LayerLightShadows {
            lights,
            extra_directional: rows,
        }));
    }
    renderer.set_translucent_layers(vec![layer]);
    let post = post();
    let mut f = frame(scene, camera, W, H, &post, SUN);
    f.directional = DirectionalLightUniform::new(SUN, [1.0, 0.96, 0.9], sun_lux);
    renderer.render_offscreen(device, &f).expect("frame").pixels
}

fn depth_target(device: &RenderDevice, size: [u32; 2], depth: f32) -> wgpu::TextureView {
    let texture = device.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("extra shaft test depth"),
        size: wgpu::Extent3d {
            width: size[0],
            height: size[1],
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Depth32Float,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    let mut encoder = device
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
    drop(encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("extra shaft test depth clear"),
        color_attachments: &[],
        depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
            view: &view,
            depth_ops: Some(wgpu::Operations {
                load: wgpu::LoadOp::Clear(depth),
                store: wgpu::StoreOp::Store,
            }),
            stencil_ops: None,
        }),
        timestamp_writes: None,
        occlusion_query_set: None,
        multiview_mask: None,
    }));
    device.queue.submit([encoder.finish()]);
    view
}

fn wall_depth(fov_y: f32, near: f32, far: f32, dist: f32) -> f32 {
    let proj = regia_core::glam::camera::rh::proj::directx::perspective(fov_y, 1.0, near, far);
    let c = proj * Vec4::new(0.0, 0.0, -dist, 1.0);
    c.z / c.w
}

/// A box caster rasterized into a 256×256 orthographic extra-light shadow tile, mirroring
/// `water_shafts_occluders.rs`.
fn extra_shadow_with_box(
    device: &RenderDevice,
    to_light: Vec3,
    caster: Option<([f32; 3], [f32; 3])>,
) -> EngineLights {
    const MAP: u32 = 256;
    const EXTENT: f32 = 60.0;
    let center = Vec3::new(0.0, 0.0, 10.0);
    let eye = center + to_light * 50.0;
    let view = regia_render::view_math::look_at_view(eye, center, Vec3::Z);
    let h = 0.5 * EXTENT;
    let vp: Mat4 = regia_core::glam::camera::rh::proj::directx::orthographic(-h, h, -h, h, 1.0, 100.0) * view;
    let inv = vp.inverse();

    let ray_box = |origin: Vec3, dir: Vec3, lo: Vec3, hi: Vec3| -> Option<f32> {
        let mut t0 = 0.0f32;
        let mut t1 = f32::INFINITY;
        for a in 0..3 {
            if dir[a].abs() < 1.0e-9 {
                if origin[a] < lo[a] || origin[a] > hi[a] {
                    return None;
                }
                continue;
            }
            let (mut n, mut f) = ((lo[a] - origin[a]) / dir[a], (hi[a] - origin[a]) / dir[a]);
            if n > f {
                std::mem::swap(&mut n, &mut f);
            }
            t0 = t0.max(n);
            t1 = t1.min(f);
            if t0 > t1 {
                return None;
            }
        }
        Some(t0)
    };

    let mut texels = vec![1.0f32; (MAP * MAP) as usize];
    if let Some((lo, hi)) = caster {
        let (lo, hi) = (Vec3::from_array(lo), Vec3::from_array(hi));
        for j in 0..MAP {
            for i in 0..MAP {
                let suv = Vec2::new((i as f32 + 0.5) / MAP as f32, (j as f32 + 0.5) / MAP as f32);
                let ndc = Vec2::new(suv.x * 2.0 - 1.0, 1.0 - suv.y * 2.0);
                let origin = inv.project_point3(Vec3::new(ndc.x, ndc.y, 0.0));
                if let Some(t) = ray_box(origin, -to_light, lo, hi) {
                    let hit = origin - to_light * t;
                    texels[(j * MAP + i) as usize] = vp.project_point3(hit).z;
                }
            }
        }
    }

    let d = &device.device;
    let atlas = d.create_texture(&wgpu::TextureDescriptor {
        label: Some("extra shaft box atlas"),
        size: wgpu::Extent3d {
            width: MAP,
            height: MAP,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::R32Float,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    device.queue.write_texture(
        atlas.as_image_copy(),
        bytemuck::cast_slice(&texels),
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(MAP * 4),
            rows_per_image: Some(MAP),
        },
        wgpu::Extent3d {
            width: MAP,
            height: MAP,
            depth_or_array_layers: 1,
        },
    );
    let view = atlas.create_view(&wgpu::TextureViewDescriptor::default());
    let mut lights = EngineLights::stand_in(d, view);
    let tile = ExtraLightTile {
        view_proj: vp.to_cols_array_2d(),
        uv: [1.0, 1.0, 0.0, 0.0],
        bias: [EXTENT / MAP as f32, 1.0 / 99.0, 0.0, 0.0],
    };
    let tiles = d.create_buffer(&wgpu::BufferDescriptor {
        label: Some("extra shaft box tiles"),
        size: size_of::<ExtraLightTile>() as u64,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    device.queue.write_buffer(&tiles, 0, bytemuck::bytes_of(&tile));
    lights.tiles = tiles;
    lights
}

fn simulate_shafts(
    device: &RenderDevice,
    body: &WaterBody,
    eye: [f32; 3],
    target: [f32; 3],
    sun_lux: f32,
    bind: Option<(&EngineLights, [[f32; 4]; 2 * MAX_EXTRA_DIRECTIONAL])>,
) -> Vec<[f32; 4]> {
    let water = WaterRenderer::new(device);
    water.set_tier(WaterTier::High);
    water.set_underwater(true);
    water.set_clock(WaterClock {
        tick: TICK,
        ..WaterClock::default()
    });
    water.set_bodies(&[body]);
    water.set_ambient_lux(18_000.0);
    let layer = water.layer();
    if let Some((lights, rows)) = bind {
        layer.bind_light_shadows(Some(&LayerLightShadows {
            lights,
            extra_directional: rows,
        }));
    }
    let to_sun = (-Vec3::from_array(SUN)).normalize().to_array();
    let cam = LayerCamera {
        eye,
        target,
        up: [0.0, 1.0, 0.0],
        fov_y: 1.1,
        near: 0.1,
        far: 500.0,
        width: W,
        height: H,
        exposure: 1.0,
        display_exposure: 1.0,
        hdr: true,
        sun_direction: to_sun,
        sun_color: [1.0, 0.97, 0.92],
        sun_illuminance: sun_lux,
        sky_ambient: None,
    };
    let depth = depth_target(device, [W, H], wall_depth(1.1, 0.1, 500.0, 9.0));
    let mut encoder = device
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
    layer.simulate(&depth, &cam, &mut encoder);
    device.queue.submit([encoder.finish()]);
    water
        .read_shafts()
        .expect("shaft pass must run when sun or extra light is active")
        .0
}

/// With no extra light bound (or zeroed rows), caustics and shafts are byte-identical to baseline.
#[test]
fn no_extra_light_caustics_and_shafts_are_byte_identical() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let scene = stream_scene();
    let body = clear_caustic_plane(2.5, false);
    let under_cam = Camera {
        eye: [4.0, 0.8, 0.0],
        target: [12.0, -0.3, 0.0],
        fov_y: 0.95,
    };
    let atlas = fake_lights(&device, scene_tile(), 1.0);
    let unbound = render_caustic_frame(&device, &scene, &body, under_cam, 90_000.0, None);
    let zeroed = render_caustic_frame(
        &device,
        &scene,
        &body,
        under_cam,
        90_000.0,
        Some((&atlas, [[0.0; 4]; 2 * MAX_EXTRA_DIRECTIONAL])),
    );
    assert_eq!(
        unbound, zeroed,
        "zeroed extra rows must be byte-identical to unbound"
    );

    let shafts_unbound = simulate_shafts(
        &device,
        &body,
        [0.0, -2.0, -1.0],
        [0.0, -2.6, 8.0],
        90_000.0,
        None,
    );
    let shafts_zeroed = simulate_shafts(
        &device,
        &body,
        [0.0, -2.0, -1.0],
        [0.0, -2.6, 8.0],
        90_000.0,
        Some((&atlas, [[0.0; 4]; 2 * MAX_EXTRA_DIRECTIONAL])),
    );
    assert_eq!(
        shafts_unbound, shafts_zeroed,
        "shaft readback with zeroed extra rows must be byte-identical to unbound"
    );
}

/// Extra directional light contributes shadowed caustics on the bed (above water) and underwater
/// scene: even with the primary sun turned off, a lit extra light focuses caustics on the bed,
/// a far-plane shadow atlas matches unshadowed byte-for-byte, and a near-plane shadow atlas
/// shadows it completely (byte-identical to no extra light).
#[test]
fn extra_directional_light_adds_shadowed_caustics_above_and_underwater() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let scene = stream_scene();
    let lit_atlas = fake_lights(&device, scene_tile(), 1.0);
    let dark_atlas = fake_lights(&device, scene_tile(), 0.0);

    // Sun off so every caustic pattern comes strictly from the bound extra directional light!
    let above_body = clear_caustic_plane(0.6, false);
    let above_cam = Camera {
        eye: [4.0, 2.8, 2.2],
        target: [6.0, -0.3, 0.0],
        fov_y: 0.9,
    };
    let none_above = render_caustic_frame(&device, &scene, &above_body, above_cam, 0.0, None);
    let unshadowed_above = render_caustic_frame(
        &device,
        &scene,
        &above_body,
        above_cam,
        0.0,
        Some((&dark_atlas, extra_rows(0.0))),
    );
    let lit_above = render_caustic_frame(
        &device,
        &scene,
        &above_body,
        above_cam,
        0.0,
        Some((&lit_atlas, extra_rows(1.0))),
    );
    let shadowed_above = render_caustic_frame(
        &device,
        &scene,
        &above_body,
        above_cam,
        0.0,
        Some((&dark_atlas, extra_rows(1.0))),
    );

    // Compare against the same scene with caustics OFF + extra light ON so we prove the caustics
    // pass itself (not just extra glint/inscatter) changed pixels on the bed!
    let mut no_caustic_body = above_body.clone();
    no_caustic_body.look.caustics.enabled = false;
    let no_caustic_extra = render_caustic_frame(
        &device,
        &scene,
        &no_caustic_body,
        above_cam,
        0.0,
        Some((&lit_atlas, extra_rows(1.0))),
    );
    let caustic_diff = differing(&no_caustic_extra, &lit_above);
    assert!(
        caustic_diff > (W * H / 40) as usize,
        "extra directional light must produce above-water caustics on the bed: only {caustic_diff} pixels changed vs caustics-off"
    );
    assert_eq!(
        differing(&lit_above, &unshadowed_above),
        0,
        "far-plane atlas must match unshadowed extra-light caustics"
    );
    assert_eq!(
        differing(&shadowed_above, &none_above),
        0,
        "near-plane atlas must fully shadow extra-light caustics (byte-identical to no extra light)"
    );

    // Underwater receiver caustics (sun off, extra light lit vs caustics-off vs shadowed).
    let under_body = clear_caustic_plane(2.2, false);
    let under_cam = Camera {
        eye: [4.0, 0.8, 0.0],
        target: [12.0, -0.3, 0.0],
        fov_y: 0.95,
    };
    let mut no_caustic_under = under_body.clone();
    no_caustic_under.look.caustics.enabled = false;
    let under_no_caustic = render_caustic_frame(
        &device,
        &scene,
        &no_caustic_under,
        under_cam,
        0.0,
        Some((&lit_atlas, extra_rows(1.0))),
    );
    let under_lit = render_caustic_frame(
        &device,
        &scene,
        &under_body,
        under_cam,
        0.0,
        Some((&lit_atlas, extra_rows(1.0))),
    );
    let under_shadowed = render_caustic_frame(
        &device,
        &scene,
        &under_body,
        under_cam,
        0.0,
        Some((&dark_atlas, extra_rows(1.0))),
    );
    let under_none = render_caustic_frame(&device, &scene, &under_body, under_cam, 0.0, None);
    let under_caustic_diff = differing(&under_no_caustic, &under_lit);
    assert!(
        under_caustic_diff > (W * H / 40) as usize,
        "extra directional light must produce underwater caustics/shafts: only {under_caustic_diff} pixels changed vs caustics-off"
    );
    assert_eq!(
        differing(&under_shadowed, &under_none),
        0,
        "near-plane atlas must fully shadow underwater extra-light caustics/shafts"
    );
}

/// Extra directional light contributes volumetric shafts both underwater and from above, cut by
/// its own shadow map (an above-water deck slab and a near-plane shadow clear).
#[test]
fn extra_directional_light_adds_shadowed_shafts_underwater_and_from_above() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let to_extra = (-Vec3::from_array(EXTRA)).normalize();
    let clear_lights = extra_shadow_with_box(&device, to_extra, None);
    let deck_lights = extra_shadow_with_box(&device, to_extra, Some(([-4.0, 2.0, 2.0], [4.0, 2.5, 25.0])));
    let dark_atlas = fake_lights(&device, scene_tile(), 0.0);

    // 1. Underwater shafts driven solely by the extra directional light (sun_lux = 0).
    // Place the camera inside the deck's shadow looking along the deck (mirroring `SHADE_EYE` in
    // `water_shafts_occluders.rs`) and also test an underwater cave roof below the surface.
    let body = clear_caustic_plane(LEVEL, false);
    let roof_lights = extra_shadow_with_box(&device, to_extra, Some(([-4.0, -1.2, 2.0], [4.0, -0.8, 25.0])));
    let eye = [-0.9, -2.0, 6.0];
    let target = [-0.9, -2.6, 15.0];
    let unshadowed = simulate_shafts(
        &device,
        &body,
        eye,
        target,
        0.0,
        Some((&clear_lights, extra_rows(0.0))),
    );
    let lit = simulate_shafts(
        &device,
        &body,
        eye,
        target,
        0.0,
        Some((&clear_lights, extra_rows(1.0))),
    );
    let deck = simulate_shafts(
        &device,
        &body,
        eye,
        target,
        0.0,
        Some((&deck_lights, extra_rows(1.0))),
    );
    let roof = simulate_shafts(
        &device,
        &body,
        eye,
        target,
        0.0,
        Some((&roof_lights, extra_rows(1.0))),
    );
    let shadowed = simulate_shafts(
        &device,
        &body,
        eye,
        target,
        0.0,
        Some((&dark_atlas, extra_rows(1.0))),
    );

    let mean_luma = |buf: &[[f32; 4]]| -> f32 {
        buf.iter()
            .map(|c| 0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2])
            .sum::<f32>()
            / buf.len().max(1) as f32
    };
    let lit_mean = mean_luma(&lit);
    let deck_mean = mean_luma(&deck);
    let roof_mean = mean_luma(&roof);
    let dark_mean = mean_luma(&shadowed);
    assert!(
        lit_mean > 1.0,
        "extra directional light must produce non-zero underwater shafts: mean {lit_mean}"
    );
    assert_eq!(
        lit, unshadowed,
        "clear shadow map must match unshadowed extra shafts"
    );
    assert!(
        deck_mean < lit_mean * 0.75,
        "above-water deck in the extra light's shadow tile must cut its underwater shafts: deck {deck_mean} vs lit {lit_mean}"
    );
    assert!(
        roof_mean < lit_mean * 0.85,
        "underwater roof in the extra light's shadow tile must cut its underwater shafts: roof {roof_mean} vs lit {lit_mean}"
    );
    assert!(
        dark_mean == 0.0,
        "near-plane shadow atlas must zero extra-light shafts: got {dark_mean}"
    );

    // 2. Shafts seen from above (`shafts_from_above: true`, sun_lux = 0, extra light lit vs dark).
    let above_body = clear_caustic_plane(LEVEL, true);
    let above_lit = simulate_shafts(
        &device,
        &above_body,
        [0.0, 3.0, -4.0],
        [0.0, -2.0, 5.0],
        0.0,
        Some((&clear_lights, extra_rows(1.0))),
    );
    let above_dark = simulate_shafts(
        &device,
        &above_body,
        [0.0, 3.0, -4.0],
        [0.0, -2.0, 5.0],
        0.0,
        Some((&dark_atlas, extra_rows(1.0))),
    );
    assert!(
        mean_luma(&above_lit) > 0.5,
        "extra directional light must produce shafts seen from above: mean {}",
        mean_luma(&above_lit)
    );
    assert_eq!(
        mean_luma(&above_dark),
        0.0,
        "shadowed extra directional light must produce zero shafts from above"
    );

    // 3. With sun ON and extra light fully shadowed, shafts match sun-only byte-for-byte.
    let sun_only = simulate_shafts(&device, &body, eye, target, 90_000.0, None);
    let sun_plus_shadowed_extra = simulate_shafts(
        &device,
        &body,
        eye,
        target,
        90_000.0,
        Some((&dark_atlas, extra_rows(1.0))),
    );
    assert_eq!(
        sun_plus_shadowed_extra, sun_only,
        "fully shadowed extra light must leave sun shafts byte-identical"
    );
}

/// `FrameRenderer::set_lights_views` forwards active extra directional lights to the water layer
/// automatically (without manual `bind_light_shadows`).
#[test]
fn frame_renderer_forwards_extra_directional_lights_to_water_caustics() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let scene = stream_scene();
    let body = clear_caustic_plane(2.2, false);
    let cam = Camera {
        eye: [4.0, 0.8, 0.0],
        target: [12.0, -0.3, 0.0],
        fov_y: 0.95,
    };

    let mut renderer = FrameRenderer::new();
    renderer.set_studio_sky(&device, Some(STUDIO_SKY));
    let mut views = LightsViews::default();
    views
        .extra_directional
        .push(DirectionalLightUniform::new(EXTRA, [1.0, 0.9, 0.8], 80_000.0));
    views.extra_shadows[0] = true;
    renderer.set_lights_views(&views);

    let water = WaterRenderer::new(&device);
    water.set_tier(WaterTier::High);
    water.set_underwater(true);
    water.set_clock(WaterClock {
        tick: TICK,
        ..WaterClock::default()
    });
    water.set_bodies(&[&body]);
    water.set_ambient_lux(18_000.0);
    renderer.set_translucent_layers(vec![water.layer()]);

    let post = post();
    let mut f = frame(&scene, cam, W, H, &post, SUN);
    f.directional = DirectionalLightUniform::new(SUN, [1.0, 0.96, 0.9], 0.0);
    renderer
        .render_offscreen(&device, &f)
        .expect("frame with frame-forwarded extra light");

    let stats = water.stats();
    assert_eq!(
        stats.extra_lights, 1,
        "FrameRenderer must forward its extra directional light to WaterLayer: {stats:?}"
    );
}
