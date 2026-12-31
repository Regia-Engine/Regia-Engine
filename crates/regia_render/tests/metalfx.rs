// SPDX-License-Identifier: MPL-2.0
//! MetalFX on a real device (ADR-16909).
//!
//! The temporal scaler is run twice: straight through the vendor boundary on an analytic pattern
//! (output size, finite values, error against the supersampled pattern, the sign of the motion
//! vectors, inputs smaller than the scaler was created for), and inside the frame against the
//! built-in TSR on the same scene (temporal stability, distance from the native frame). The spatial
//! scaler has one test of its own.
//!
//! ```text
//! MTL_DEBUG_LAYER=1 cargo test -p regia_render --features metalfx --test metalfx -- --nocapture
//! ```
#![cfg(all(feature = "metalfx", target_os = "macos"))]

use regia_render::upscaler::plugin::{GpuUpscaleContext, UpscaleFrame, UpscaleParams, Upscaler};
use regia_render::upscaler::vendor::metalfx::{
    MetalFx, MetalFxSpatial, SpatialColor, SpatialDesc, status_on_device,
};
use regia_render::upscaler::vendor::{JitterSequence, VendorBackend};
use regia_render::upscaler::{UpscaleQuality, VendorUpscaler};
use regia_render::{
    DirectionalLightUniform, FrameQuality, FrameRenderer, LabMaterial, LabMesh, LabScene, LabVertex,
    PostSettings, RenderDevice, RenderProfile, RenderProfilePreset, TemporalUpscaler,
};

const DISPLAY: (u32, u32) = (640, 360);

/// Device creation and teardown one at a time.
static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The device, or `None` where this Mac's GPU has no MetalFX (a virtual machine).
fn device() -> Option<RenderDevice> {
    let device = RenderDevice::headless().expect("a Metal device");
    let status = status_on_device(&device.device);
    eprintln!("adapter {:?}\nMetalFX {status:?}", device.adapter.get_info());
    if status.temporal == Some(true) && status.spatial == Some(true) {
        Some(device)
    } else {
        eprintln!("skipped: MetalFX is not available here ({:?})", status.code);
        None
    }
}

// ---------------------------------------------------------------- half floats

/// `value` as binary16 bits, rounded down in magnitude. The patterns stay in the normal range.
fn half(value: f32) -> u16 {
    if value < 6.2e-5 {
        return if value <= -6.2e-5 {
            half(-value) | 0x8000
        } else {
            0
        };
    }
    let bits = value.to_bits();
    let exponent = ((bits >> 23) & 0xff) - 112;
    ((exponent << 10) | ((bits >> 13) & 0x3ff)) as u16
}

fn from_half(bits: u16) -> f32 {
    let sign = if bits & 0x8000 == 0 { 1.0 } else { -1.0 };
    let exponent = i32::from((bits >> 10) & 0x1f);
    let mantissa = f32::from(bits & 0x3ff) / 1024.0;
    sign * match exponent {
        0 => mantissa * 2.0f32.powi(-14),
        31 if mantissa == 0.0 => f32::INFINITY,
        31 => f32::NAN,
        _ => (1.0 + mantissa) * 2.0f32.powi(exponent - 15),
    }
}

// ---------------------------------------------------------------- the analytic pattern

/// A linear HDR pattern over the image (`u`, `v` in 0–1): slanted bars and a disc over a gradient.
fn pattern(u: f32, v: f32) -> [f32; 3] {
    let (x, y) = (u * 16.0, v * 9.0);
    let bar = ((x * 0.94 + y * 0.34) * 1.7).rem_euclid(1.0) < 0.3;
    let disc = (x - 8.0).hypot(y - 4.5) < 2.2;
    let ground = [0.05 + 0.1 * u, 0.08, 0.05 + 0.1 * v];
    match (disc, bar) {
        (true, _) => [2.5, 1.6, 0.4],
        (false, true) => [0.6, 0.7, 0.9],
        (false, false) => ground,
    }
}

/// The pattern box-filtered over each pixel of a `size` image, `shift` in UV having been added to
/// where the pattern sits.
fn truth(size: (u32, u32), shift: [f32; 2]) -> Vec<[f32; 3]> {
    const TAPS: u32 = 8;
    let mut image = Vec::with_capacity((size.0 * size.1) as usize);
    for y in 0..size.1 {
        for x in 0..size.0 {
            let mut sum = [0.0; 3];
            for tap in 0..TAPS * TAPS {
                let (sx, sy) = (tap % TAPS, tap / TAPS);
                let u = (x as f32 + (sx as f32 + 0.5) / TAPS as f32) / size.0 as f32;
                let v = (y as f32 + (sy as f32 + 0.5) / TAPS as f32) / size.1 as f32;
                let color = pattern(u - shift[0], v - shift[1]);
                for (total, channel) in sum.iter_mut().zip(color) {
                    *total += channel / (TAPS * TAPS) as f32;
                }
            }
            image.push(sum);
        }
    }
    image
}

/// Root mean square difference after x ÷ (1 + x), so the bright disc does not decide the number.
fn rmse(a: &[[f32; 3]], b: &[[f32; 3]]) -> f32 {
    assert_eq!(a.len(), b.len());
    let compress = |x: f32| x.max(0.0) / (1.0 + x.max(0.0));
    let sum: f32 = a
        .iter()
        .flatten()
        .zip(b.iter().flatten())
        .map(|(x, y)| (compress(*x) - compress(*y)).powi(2))
        .sum();
    (sum / (a.len() * 3) as f32).sqrt()
}

// ---------------------------------------------------------------- textures

fn texture(
    device: &wgpu::Device,
    size: (u32, u32),
    format: wgpu::TextureFormat,
    usage: wgpu::TextureUsages,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("metalfx test"),
        size: wgpu::Extent3d {
            width: size.0,
            height: size.1,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage,
        view_formats: &[],
    })
}

fn write(queue: &wgpu::Queue, target: &wgpu::Texture, texels: impl Iterator<Item = [f32; 4]>) {
    let bytes: Vec<u8> = texels
        .flat_map(|texel| texel.map(half))
        .flat_map(u16::to_le_bytes)
        .collect();
    queue.write_texture(
        target.as_image_copy(),
        &bytes,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(target.width() * 8),
            rows_per_image: None,
        },
        target.size(),
    );
}

fn read(device: &wgpu::Device, queue: &wgpu::Queue, source: &wgpu::Texture) -> Vec<[f32; 3]> {
    let pitch = (source.width() * 8).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("metalfx test readback"),
        size: u64::from(pitch) * u64::from(source.height()),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    encoder.copy_texture_to_buffer(
        source.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(pitch),
                rows_per_image: None,
            },
        },
        source.size(),
    );
    queue.submit([encoder.finish()]);
    let slice = buffer.slice(..);
    slice.map_async(wgpu::MapMode::Read, |result| result.expect("map"));
    device
        .poll(wgpu::PollType::wait_indefinitely())
        .expect("the GPU finished");
    let mapped = slice.get_mapped_range().expect("mapped");
    let mut image = Vec::with_capacity((source.width() * source.height()) as usize);
    for row in mapped.chunks_exact(pitch as usize) {
        let (texels, _) = row[..(source.width() * 8) as usize].as_chunks::<8>();
        image.extend(texels.iter().map(|t| {
            [
                from_half(u16::from_le_bytes([t[0], t[1]])),
                from_half(u16::from_le_bytes([t[2], t[3]])),
                from_half(u16::from_le_bytes([t[4], t[5]])),
            ]
        }));
    }
    image
}

// ---------------------------------------------------------------- the temporal scaler alone

/// One run of the temporal scaler over the pattern.
#[derive(Clone, Copy)]
struct Sequence {
    render: (u32, u32),
    frames: u64,
    /// How far the pattern moves each frame, in UV.
    pan: [f32; 2],
    /// Multiplies the motion vectors: 1 is right, −1 points the wrong way, 0 claims no motion.
    motion_sign: f32,
}

/// Runs the scaler and returns the last output and the pattern it should show.
fn run(device: &RenderDevice, sequence: Sequence) -> (Vec<[f32; 3]>, Vec<[f32; 3]>) {
    use wgpu::{TextureFormat, TextureUsages};
    let (gpu, queue): (&wgpu::Device, &wgpu::Queue) = (&device.device, &device.queue);
    let render = sequence.render;
    let input = TextureUsages::TEXTURE_BINDING | TextureUsages::COPY_DST;
    let color = texture(gpu, render, TextureFormat::Rgba16Float, input);
    let motion = texture(gpu, render, TextureFormat::Rgba16Float, input);
    let depth = texture(
        gpu,
        render,
        TextureFormat::Depth32Float,
        TextureUsages::TEXTURE_BINDING | TextureUsages::RENDER_ATTACHMENT,
    );
    let output = texture(
        gpu,
        DISPLAY,
        TextureFormat::Rgba16Float,
        TextureUsages::TEXTURE_BINDING
            | TextureUsages::STORAGE_BINDING
            | TextureUsages::RENDER_ATTACHMENT
            | TextureUsages::COPY_SRC
            | TextureUsages::COPY_DST,
    );
    let texels = |size: (u32, u32)| (size.0 * size.1) as usize;
    write(queue, &output, std::iter::repeat_n([0.0; 4], texels(DISPLAY)));
    let to_previous = sequence.pan.map(|axis| -axis * sequence.motion_sign);
    write(
        queue,
        &motion,
        std::iter::repeat_n([to_previous[0], to_previous[1], 0.0, 0.0], texels(render)),
    );
    let view = |t: &wgpu::Texture| t.create_view(&wgpu::TextureViewDescriptor::default());
    let (color_view, motion_view, depth_view, output_view) =
        (view(&color), view(&motion), view(&depth), view(&output));

    let mut backend = VendorBackend::new(MetalFx::for_device(gpu), UpscaleQuality::Performance);
    let jitter = JitterSequence::for_sizes(render, DISPLAY);
    let mut shift = [0.0; 2];
    for frame in 0..sequence.frames {
        shift = sequence.pan.map(|axis| axis * frame as f32);
        let offset = jitter.render_pixels(frame);
        // The projection moved the scene by `offset` pixels, so a pixel center sees the point that
        // was that far before it.
        write(
            queue,
            &color,
            (0..render.1).flat_map(|y| {
                (0..render.0).map(move |x| {
                    let u = (x as f32 + 0.5 - offset[0]) / render.0 as f32;
                    let v = (y as f32 + 0.5 - offset[1]) / render.1 as f32;
                    let [r, g, b] = pattern(u - shift[0], v - shift[1]);
                    [r, g, b, 1.0]
                })
            }),
        );
        let mut encoder = gpu.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        drop(encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("metalfx test depth"),
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: &depth_view,
                depth_ops: Some(wgpu::Operations {
                    load: wgpu::LoadOp::Clear(0.5),
                    store: wgpu::StoreOp::Store,
                }),
                stencil_ops: None,
            }),
            ..Default::default()
        }));
        let mut finished = Vec::new();
        let mut params = UpscaleParams::new(render, DISPLAY);
        params.jitter = jitter.ndc(frame, render);
        params.reset = frame == 0;
        Upscaler::upscale(
            &mut backend,
            &mut GpuUpscaleContext {
                device: gpu,
                queue,
                encoder: &mut encoder,
                output: &output_view,
                finished: &mut finished,
            },
            &UpscaleFrame {
                color: &color_view,
                depth: Some(&depth_view),
                motion: Some(&motion_view),
                reactive: None,
                transparency: None,
                params,
            },
        )
        .expect("the scaler ran");
        finished.push(encoder.finish());
        queue.submit(finished);
    }
    assert_eq!(backend.stats().evaluations, sequence.frames);
    assert_eq!(
        backend.stats().features_created,
        1,
        "one scaler for the whole run"
    );
    (read(gpu, queue, &output), truth(DISPLAY, shift))
}

fn assert_finite(image: &[[f32; 3]]) {
    assert_eq!(image.len(), (DISPLAY.0 * DISPLAY.1) as usize);
    assert!(
        image.iter().flatten().all(|c| c.is_finite()),
        "the output holds a NaN or an infinity"
    );
}

#[test]
fn a_still_pattern_gains_detail_over_the_frames() {
    let _gpu = serial();
    let Some(device) = device() else { return };
    let still = |render, frames| Sequence {
        render,
        frames,
        pan: [0.0; 2],
        motion_sign: 1.0,
    };
    let half_size = (DISPLAY.0 / 2, DISPLAY.1 / 2);
    let (first, expected) = run(&device, still(half_size, 1));
    let (last, _) = run(&device, still(half_size, 32));
    assert_finite(&first);
    assert_finite(&last);
    let (first, last) = (rmse(&first, &expected), rmse(&last, &expected));
    eprintln!("RMSE against the supersampled pattern: 1 frame {first:.4}, 32 frames {last:.4}");
    assert!(
        last < first * 0.8,
        "32 jittered frames resolve no more than one: {last:.4} against {first:.4}"
    );

    // Dynamic resolution: inputs smaller than the size the scaler was created for.
    let (small, _) = run(&device, still((256, 144), 32));
    assert_finite(&small);
    let small = rmse(&small, &expected);
    eprintln!("RMSE at 256x144: {small:.4}");
    assert!(
        small < first,
        "0.4 scale after 32 frames: {small:.4} against {first:.4}"
    );
}

#[test]
fn motion_vectors_point_to_the_previous_frame() {
    let _gpu = serial();
    let Some(device) = device() else { return };
    // 2.5 and 1.25 display pixels a frame.
    let pan = [2.5 / DISPLAY.0 as f32, 1.25 / DISPLAY.1 as f32];
    let moving = |motion_sign| {
        let (image, expected) = run(
            &device,
            Sequence {
                render: (DISPLAY.0 / 2, DISPLAY.1 / 2),
                frames: 24,
                pan,
                motion_sign,
            },
        );
        assert_finite(&image);
        rmse(&image, &expected)
    };
    let (right, wrong, none) = (moving(1.0), moving(-1.0), moving(0.0));
    eprintln!("RMSE while panning: right {right:.4}, reversed {wrong:.4}, no motion {none:.4}");
    assert!(right < wrong, "reversed vectors look better: the sign is wrong");
    assert!(right < none, "zero vectors look better: the scale is wrong");
}

// ---------------------------------------------------------------- the spatial scaler

#[test]
fn the_spatial_scaler_enlarges_one_image() {
    use wgpu::{TextureFormat, TextureUsages};
    let _gpu = serial();
    let Some(device) = device() else { return };
    let (gpu, queue): (&wgpu::Device, &wgpu::Queue) = (&device.device, &device.queue);
    let input = (DISPLAY.0 / 2, DISPLAY.1 / 2);
    let desc = SpatialDesc {
        input,
        output: DISPLAY,
        format: TextureFormat::Rgba16Float,
        color: SpatialColor::Hdr,
    };
    let mut scaler = MetalFxSpatial::new(gpu, queue, desc).expect("a spatial scaler");
    let color = texture(
        gpu,
        input,
        TextureFormat::Rgba16Float,
        TextureUsages::TEXTURE_BINDING | TextureUsages::COPY_DST,
    );
    let small = truth(input, [0.0; 2]);
    write(queue, &color, small.iter().map(|[r, g, b]| [*r, *g, *b, 1.0]));
    for _ in 0..2 {
        let commands = scaler.upscale(&color).expect("the scaler ran");
        queue.submit([commands]);
    }
    assert_eq!((scaler.output().width(), scaler.output().height()), DISPLAY);
    let image = read(gpu, queue, scaler.output());
    assert_finite(&image);
    let expected = truth(DISPLAY, [0.0; 2]);
    let nearest: Vec<[f32; 3]> = (0..DISPLAY.1)
        .flat_map(|y| (0..DISPLAY.0).map(move |x| (y / 2 * input.0 + x / 2) as usize))
        .map(|index| small[index])
        .collect();
    let (scaled, nearest) = (rmse(&image, &expected), rmse(&nearest, &expected));
    eprintln!("spatial RMSE {scaled:.4}, nearest {nearest:.4}");
    assert!(
        scaled < nearest,
        "no better than repeating pixels: {scaled:.4} against {nearest:.4}"
    );

    let wrong_size = texture(
        gpu,
        DISPLAY,
        TextureFormat::Rgba16Float,
        TextureUsages::TEXTURE_BINDING,
    );
    assert!(scaler.upscale(&wrong_size).is_err());
}

// ---------------------------------------------------------------- inside the frame

fn quad(corners: [[f32; 3]; 4], material: usize) -> LabMesh {
    LabMesh {
        vertices: corners
            .iter()
            .zip([[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]])
            .map(|(p, uv)| LabVertex::from_pos_normal_uv(*p, [0.0, 0.0, 1.0], uv))
            .collect(),
        indices: vec![0, 1, 2, 0, 2, 3],
        material,
        ..LabMesh::unskinned()
    }
}

/// Thin slats at many angles over a dark backdrop: every edge crosses pixels, nothing moves.
fn slats() -> LabScene {
    let mut meshes = vec![quad(
        [
            [-40.0, -20.0, -12.0],
            [40.0, -20.0, -12.0],
            [40.0, 25.0, -12.0],
            [-40.0, 25.0, -12.0],
        ],
        0,
    )];
    for index in 0..14 {
        let (s, c) = (index as f32 * 0.224).sin_cos();
        let (cx, cy) = (index as f32 * 0.55 - 3.6, 1.5 + 1.1 * (index as f32 * 1.7).sin());
        let at = |x: f32, y: f32| [cx + x * c - y * s, cy + x * s + y * c, -6.0];
        meshes.push(quad(
            [at(-1.1, -0.03), at(1.1, -0.03), at(1.1, 0.03), at(-1.1, 0.03)],
            1,
        ));
    }
    LabScene {
        width: DISPLAY.0,
        height: DISPLAY.1,
        eye: [0.0, 1.5, 0.0],
        target: [0.0, 1.5, -6.0],
        fov_y: 0.9,
        near: 0.1,
        far: 500.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: true,
        exposure_ev: 14.0,
        ambient_lux: 20_000.0,
        double_sided: false,
        post: None,
        directional: DirectionalLightUniform::new([0.2, -0.5, -0.8], [1.0, 1.0, 1.0], 100_000.0),
        local_lights: Vec::new(),
        materials: [0.03, 0.8]
            .map(|gray| LabMaterial {
                base_color: [gray, gray, gray, 1.0],
                roughness: 1.0,
                ..LabMaterial::default()
            })
            .to_vec(),
        meshes,
    }
}

fn quality(scale: f32) -> FrameQuality {
    let mut q = FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::DesktopHigh));
    q.taau = true;
    q.render_scale_permille = (scale * 1000.0).round() as u16;
    q
}

/// Mean absolute difference of the green channel, in 8-bit levels.
fn mean_abs(a: &[u8], b: &[u8]) -> f32 {
    assert_eq!(a.len(), b.len());
    let (a, _) = a.as_chunks::<4>();
    let (b, _) = b.as_chunks::<4>();
    let sum: f32 = a.iter().zip(b).map(|(x, y)| f32::from(x[1].abs_diff(y[1]))).sum();
    sum / a.len().max(1) as f32
}

/// Renders the still scene and returns the last image and the mean change from one frame to the
/// next over the frames after the history has filled.
fn settle(device: &RenderDevice, renderer: &mut FrameRenderer, scale: f32) -> (Vec<u8>, f32) {
    const WARM: usize = 32;
    const MEASURED: usize = 32;
    let post = PostSettings {
        auto_exposure: false,
        exposure_ev: 14.0,
        bloom: false,
        taa: false,
        ..PostSettings::golden_deterministic()
    };
    let scene = slats();
    let mut frame = scene.as_frame_scene_with_quality(quality(scale));
    frame.post = Some(&post);
    let mut last: Vec<u8> = Vec::new();
    let mut change = 0.0;
    for index in 0..WARM + MEASURED {
        let pixels = renderer.render_offscreen(device, &frame).expect("frame").pixels;
        if index >= WARM {
            change += mean_abs(&pixels, &last) / MEASURED as f32;
        }
        last = pixels;
    }
    (last, change)
}

/// Prints the change per frame and the distance from native for both upscalers. It asserts only that
/// every frame ran MetalFX: no stability bar is set (ADR-16909).
#[test]
fn the_frame_runs_metalfx_and_reports_stability_beside_tsr() {
    let _gpu = serial();
    let Some(device) = device() else { return };
    let builtin = |scale| {
        let mut renderer = FrameRenderer::new();
        renderer.set_temporal_upscaler(TemporalUpscaler::Tsr);
        settle(&device, &mut renderer, scale)
    };
    let (native, _) = builtin(1.0);
    for scale in [0.67, 0.5] {
        let (tsr, tsr_change) = builtin(scale);
        let mut renderer = FrameRenderer::new();
        renderer.set_temporal_upscaler(TemporalUpscaler::Tsr);
        renderer.set_vendor_upscaler(Some(VendorUpscaler::MetalFx));
        let (metalfx, metalfx_change) = settle(&device, &mut renderer, scale);
        let report = renderer.vendor_upscaler_report();
        assert!(report.active, "MetalFX did not run: {report:?}");
        assert_eq!(report.fallbacks, 0, "{report:?}");
        assert_eq!(metalfx.len(), (DISPLAY.0 * DISPLAY.1 * 4) as usize);
        let (tsr_error, metalfx_error) = (mean_abs(&tsr, &native), mean_abs(&metalfx, &native));
        eprintln!(
            "scale {scale}: change per frame TSR {tsr_change:.4}, MetalFX {metalfx_change:.4}; \
             distance from native TSR {tsr_error:.3}, MetalFX {metalfx_error:.3} (8-bit levels)"
        );
    }
}
