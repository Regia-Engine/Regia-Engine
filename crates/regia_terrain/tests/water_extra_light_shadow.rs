// SPDX-License-Identifier: MPL-2.0
//! The water receives the frame's extra directional lights and their shadows (ADR-10495) through
//! `TranslucentLayer::bind_light_shadows`, end to end on the GPU (lavapipe): the stream scene of
//! `water_body_frame`, an extra light bound with a one-tile fake tile list and a 1 × 1 fake atlas
//! whose tile covers the whole scene.
//!
//! No golden image: every check compares frames of the same run. The texel at the far plane leaves
//! the light on the water (the frame equals the frame with the light bound unshadowed); the texel
//! at the near plane shadows the water everywhere (the frame equals the frame without the light,
//! byte for byte, since a shadowed light adds nothing). The frame's own atlas is `Depth32Float`
//! (`depth_target`), and that view has to take the same path.

mod water_scene;

use regia_render::{EngineLights, FrameRenderer, LayerLightShadows, MAX_EXTRA_DIRECTIONAL, RenderDevice};
use regia_terrain::water_body::WaterFrameStats;
use regia_terrain::water_body::receive::ExtraLightTile;
use regia_terrain::{WaterClock, WaterRenderer, WaterTier};
use water_scene::{NEAR, StreamScene, frame, post, stream_scene};

const W: u32 = 192;
const H: u32 = 108;
const SUN: [f32; 3] = [0.35, -0.65, -0.55];
/// The extra light's travel direction: high, from the camera's left.
const EXTRA: [f32; 3] = [-0.3, -0.9, 0.3];

fn device() -> RenderDevice {
    match RenderDevice::shared_headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    }
}

/// One orthographic tile over the whole scene: clip x = x / 200, y = −z / 200, depth
/// 0.5 − y / 400 (the water sits near depth 0.5).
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

/// The fake frame light data: the stand-in light buffers, `tile` as the whole tile list and a
/// 1 × 1 `R32Float` atlas holding `depth`.
fn fake_lights(device: &RenderDevice, tile: ExtraLightTile, depth: f32) -> EngineLights {
    let d = &device.device;
    let atlas = d.create_texture(&wgpu::TextureDescriptor {
        label: Some("fake extra-light atlas"),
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
        label: Some("fake extra-light tiles"),
        size: size_of::<ExtraLightTile>() as u64,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    device.queue.write_buffer(&tiles, 0, bytemuck::bytes_of(&tile));
    lights.tiles = tiles;
    lights
}

/// The frame's shadow atlas, as `depth_target` builds it: `Depth32Float`, a render attachment
/// and a texture binding, copy source, no other view formats, cleared to `depth`. The default
/// view is what `EngineLights::atlas` holds.
fn depth_lights(device: &RenderDevice, tile: ExtraLightTile, depth: f32) -> EngineLights {
    let d = &device.device;
    let atlas = d.create_texture(&wgpu::TextureDescriptor {
        label: Some("frame shadow atlas"),
        size: wgpu::Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Depth32Float,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT
            | wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = atlas.create_view(&wgpu::TextureViewDescriptor::default());
    let mut encoder = d.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("clear frame shadow atlas"),
    });
    drop(encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("clear frame shadow atlas"),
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
    let mut lights = EngineLights::stand_in(d, view);
    let tiles = d.create_buffer(&wgpu::BufferDescriptor {
        label: Some("frame shadow tiles"),
        size: size_of::<ExtraLightTile>() as u64,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    device.queue.write_buffer(&tiles, 0, bytemuck::bytes_of(&tile));
    lights.tiles = tiles;
    lights
}

/// The rows with one extra light in slot 0 carrying tile `code`.
fn rows(code: f32) -> [[f32; 4]; 2 * MAX_EXTRA_DIRECTIONAL] {
    let mut rows = [[0.0; 4]; 2 * MAX_EXTRA_DIRECTIONAL];
    rows[0] = [EXTRA[0], EXTRA[1], EXTRA[2], 1.0];
    rows[1] = [60_000.0, 55_000.0, 50_000.0, code];
    rows
}

/// `None`: the layer gets no light shadows at all.
fn render(
    device: &RenderDevice,
    scene: &StreamScene,
    bind: Option<(&EngineLights, f32)>,
) -> (Vec<u8>, WaterFrameStats) {
    let mut renderer = FrameRenderer::new();
    let water = WaterRenderer::new(device);
    water.set_tier(WaterTier::High);
    water.set_clock(WaterClock {
        tick: 120,
        ..WaterClock::default()
    });
    water.set_bodies(&[&scene.stream]);
    water.set_ambient_lux(18_000.0);
    let layer = water.layer();
    if let Some((lights, code)) = bind {
        layer.bind_light_shadows(Some(&LayerLightShadows {
            lights,
            extra_directional: rows(code),
        }));
    }
    renderer.set_translucent_layers(vec![layer]);
    let post = post();
    let pixels = renderer
        .render_offscreen(device, &frame(scene, NEAR, W, H, &post, SUN))
        .expect("frame")
        .pixels;
    (pixels, water.stats())
}

fn differing(a: &[u8], b: &[u8]) -> usize {
    a.as_chunks::<4>()
        .0
        .iter()
        .zip(b.as_chunks::<4>().0)
        .filter(|(p, q)| p != q)
        .count()
}

/// ADR-10495: the override binds the fake tile list and atlas, the light lights the water, and the
/// shading follows the atlas texel: far texel = lit (as unshadowed), near texel = shadowed (as no
/// light at all). The stats name the light and whether it was looked up.
#[test]
fn water_receives_the_extra_light_shadow_through_the_layer() {
    let device = device();
    let scene = stream_scene();
    let lit_atlas = fake_lights(&device, scene_tile(), 1.0);
    let dark_atlas = fake_lights(&device, scene_tile(), 0.0);

    let (none, none_stats) = render(&device, &scene, None);
    assert_eq!((none_stats.extra_lights, none_stats.extra_light_shadows), (0, 0));

    let (unshadowed, stats) = render(&device, &scene, Some((&dark_atlas, 0.0)));
    assert_eq!((stats.extra_lights, stats.extra_light_shadows), (1, 0));
    let changed = differing(&none, &unshadowed);
    assert!(
        changed > (W * H / 50) as usize,
        "the extra light must light the water: {changed} pixels changed"
    );

    let (lit, stats) = render(&device, &scene, Some((&lit_atlas, 1.0)));
    assert_eq!((stats.extra_lights, stats.extra_light_shadows), (1, 1));
    assert_eq!(
        differing(&lit, &unshadowed),
        0,
        "a far-plane texel leaves the light on the water"
    );

    let (shadowed, _) = render(&device, &scene, Some((&dark_atlas, 1.0)));
    assert_eq!(
        differing(&shadowed, &none),
        0,
        "a near-plane texel shadows the water: the frame is the frame without the light"
    );
}

/// The atlas the frame actually binds is `Depth32Float` (`depth_target`: a render attachment and
/// a texture binding, copy source, no other view formats). `EngineLights` holds that view. wgpu
/// accepts a depth view on the unfilterable-float binding the water uses, and `textureLoad`
/// returns the depth. A tile code of 0 must still light the water, and a near-plane clear must
/// shadow it the same way the `R32Float` near texel does. The stand-in above never builds this
/// texture.
#[test]
fn the_frame_depth_atlas_shadows_the_water() {
    let device = device();
    let scene = stream_scene();
    let atlas = depth_lights(&device, scene_tile(), 0.0);
    let (none, _) = render(&device, &scene, None);

    let (unshadowed, stats) = render(&device, &scene, Some((&atlas, 0.0)));
    assert_eq!((stats.extra_lights, stats.extra_light_shadows), (1, 0));
    let changed = differing(&none, &unshadowed);
    assert!(
        changed > (W * H / 50) as usize,
        "a zero tile code on the frame's depth atlas must still light the water: {changed} pixels changed"
    );

    let (shadowed, stats) = render(&device, &scene, Some((&atlas, 1.0)));
    assert_eq!((stats.extra_lights, stats.extra_light_shadows), (1, 1));
    assert_eq!(
        differing(&shadowed, &none),
        0,
        "a near-plane clear of the frame's depth atlas must shadow the water"
    );
}
