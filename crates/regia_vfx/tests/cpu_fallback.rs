// SPDX-License-Identifier: MPL-2.0
//! The GPU effects context declines a device that does not cover what it needs (ADR-16019): the
//! effects then run on the CPU and draw without a storage buffer, and the log says so once. The
//! device here is a software adapter asked for fewer storage buffers per stage than the
//! simulation binds. Its own test binary: it installs a process-wide log subscriber.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fmt::Write as _;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_render::{LayerCamera, RenderCapabilities, RenderDevice, RuntimeRenderer};
use regia_vfx::runtime::VfxGpuHandle;
use regia_vfx::{VfxPlugin, VfxRuntimePlugin, VfxScene};

const W: u32 = 96;
const H: u32 = 64;
const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;

/// Every `regia_vfx` event of this process, as `LEVEL message`.
#[derive(Clone, Default)]
struct Lines(Arc<Mutex<Vec<String>>>);

struct Message(String);

impl tracing::field::Visit for Message {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.0, "{value:?}");
        }
    }
}

impl tracing::Subscriber for Lines {
    fn enabled(&self, meta: &tracing::Metadata<'_>) -> bool {
        meta.is_event() && *meta.level() <= tracing::Level::INFO && meta.target().starts_with("regia_vfx")
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut line = Message(format!("{} ", event.metadata().level()));
        event.record(&mut line);
        self.0.lock().unwrap().push(line.0);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// A software device that allows only `storage` storage buffers in one shader stage.
fn limited_device(storage: u32) -> RenderDevice {
    let full = match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    };
    let limits = wgpu::Limits {
        max_storage_buffers_per_shader_stage: storage,
        ..full.adapter.limits()
    };
    let (device, queue) = regia_core::tasks::block_on(full.adapter.request_device(&wgpu::DeviceDescriptor {
        required_limits: limits,
        ..Default::default()
    }))
    .expect("limited device");
    let capabilities = RenderCapabilities::from_adapter(&full.adapter, &device);
    RenderDevice::from_parts(
        full.instance.clone(),
        full.adapter.clone(),
        device,
        queue,
        capabilities,
    )
}

fn app_with_smoke(device: &RenderDevice) -> App {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(16)));
    app.insert_resource(device.clone());
    app.init_resource::<RuntimeRenderer>();
    let mut lib = regia_vfx::scene::VfxLibrary::new();
    lib.add(regia_vfx::showcase::smoke()).expect("smoke");
    app.insert_resource(VfxScene::new(lib));
    app.add_plugins((VfxPlugin, VfxRuntimePlugin));
    app.world_mut()
        .resource_mut::<VfxScene>()
        .spawn("smoke", Vec3::ZERO, Vec3::Z, 7)
        .expect("spawn smoke");
    app
}

/// Runs the installed layers over a black image and counts the pixels they changed.
fn drawn_pixels(app: &App, device: &RenderDevice) -> usize {
    let d = &device.device;
    let texture = |format, usage| {
        d.create_texture(&wgpu::TextureDescriptor {
            label: Some("cpu fallback test"),
            size: wgpu::Extent3d {
                width: W,
                height: H,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage,
            view_formats: &[],
        })
    };
    let attach = wgpu::TextureUsages::RENDER_ATTACHMENT;
    let color = texture(FORMAT, attach | wgpu::TextureUsages::COPY_SRC);
    let depth = texture(
        wgpu::TextureFormat::Depth32Float,
        attach | wgpu::TextureUsages::TEXTURE_BINDING,
    );
    let (color_view, depth_view) = (
        color.create_view(&wgpu::TextureViewDescriptor::default()),
        depth.create_view(&wgpu::TextureViewDescriptor::default()),
    );
    let camera = LayerCamera {
        eye: [0.0, 3.0, 20.0],
        target: [0.0, 3.0, 0.0],
        up: [0.0, 1.0, 0.0],
        fov_y: 0.9,
        near: 0.1,
        far: 2000.0,
        width: W,
        height: H,
        exposure: 1.0,
        display_exposure: 1.0,
        hdr: false,
        sun_direction: [0.0, 1.0, 0.0],
        sun_color: [1.0; 3],
        sun_illuminance: 0.0,
        sky_ambient: None,
    };
    let mut encoder = d.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    // The far plane is 1.
    let clear_depth = |load| wgpu::RenderPassDepthStencilAttachment {
        view: &depth_view,
        depth_ops: load,
        stencil_ops: None,
    };
    let clear_color = |load| {
        Some(wgpu::RenderPassColorAttachment {
            view: &color_view,
            depth_slice: None,
            resolve_target: None,
            ops: wgpu::Operations {
                load,
                store: wgpu::StoreOp::Store,
            },
        })
    };
    drop(encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        color_attachments: &[clear_color(wgpu::LoadOp::Clear(wgpu::Color::BLACK))],
        depth_stencil_attachment: Some(clear_depth(Some(wgpu::Operations {
            load: wgpu::LoadOp::Clear(1.0),
            store: wgpu::StoreOp::Store,
        }))),
        ..Default::default()
    }));
    let layers = app
        .world()
        .resource::<RuntimeRenderer>()
        .0
        .translucent_layers()
        .to_vec();
    for layer in &layers {
        layer.simulate(&depth_view, &camera, &mut encoder);
    }
    {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            color_attachments: &[clear_color(wgpu::LoadOp::Load)],
            depth_stencil_attachment: Some(clear_depth(None)),
            ..Default::default()
        });
        for layer in &layers {
            layer.draw(&mut pass, FORMAT);
        }
    }
    device.queue.submit([encoder.finish()]);
    let img = read_rgba8(device, &color);
    img.as_chunks::<4>().0.iter().filter(|p| p[..3] != [0; 3]).count()
}

fn read_rgba8(device: &RenderDevice, texture: &wgpu::Texture) -> Vec<u8> {
    let d = &device.device;
    // 96 px rows are 384 bytes; copies need rows of a multiple of 256.
    let stride = (W * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    let buffer = d.create_buffer(&wgpu::BufferDescriptor {
        label: Some("cpu fallback readback"),
        size: u64::from(stride * H),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = d.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    encoder.copy_texture_to_buffer(
        texture.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(stride),
                rows_per_image: None,
            },
        },
        texture.size(),
    );
    device.queue.submit([encoder.finish()]);
    buffer
        .slice(..)
        .map_async(wgpu::MapMode::Read, |r| r.expect("map"));
    device.wait_idle().expect("poll");
    let data = buffer.slice(..).get_mapped_range().expect("mapped");
    data.chunks(stride as usize)
        .flat_map(|row| row[..(W * 4) as usize].to_vec())
        .collect()
}

#[test]
fn a_device_short_of_storage_buffers_runs_the_effects_on_the_cpu() {
    let lines = Lines::default();
    tracing::subscriber::set_global_default(lines.clone()).expect("one subscriber");
    // WebGPU's own default, under what the simulation binds in one stage.
    let device = limited_device(8);
    let scope = device.device.push_error_scope(wgpu::ErrorFilter::Validation);
    let mut app = app_with_smoke(&device);
    for _ in 0..60 {
        app.update();
    }
    assert!(
        !app.world().contains_resource::<VfxGpuHandle>(),
        "the GPU path declined"
    );
    let drawn = drawn_pixels(&app, &device);
    let error = regia_core::tasks::block_on(scope.pop());
    assert!(error.is_none(), "validation error: {error:?}");
    assert!(drawn > 40, "the CPU path draws the smoke: {drawn} pixels");

    let logged = lines.0.lock().unwrap().clone();
    let declines: Vec<_> = logged.iter().filter(|l| l.contains("on the CPU")).collect();
    assert_eq!(declines.len(), 1, "{logged:#?}");
    assert!(
        declines[0].contains("max_storage_buffers_per_shader_stage"),
        "{declines:?}"
    );
    assert!(!logged.iter().any(|l| l.starts_with("ERROR")), "{logged:#?}");
}
