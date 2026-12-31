// SPDX-License-Identifier: MPL-2.0
//! Display-space blending of the 2D draw list on the GPU (headless, lavapipe or a card):
//! with [`Draw2dBlendSpace::DisplaySrgb`] every pixel of the overlay equals
//! `shown = src * a + under * (1 - a)` on display values, within one output byte.
//!
//! The scene under the overlay is six gray stripes with display values 0, 10, 40, 100, 130 and
//! 255. The overlay holds colored translucent images (display values premultiplied in display
//! space), a translucent box, panels overlapping each other, an opaque image (alpha 255: exact)
//! and a fully transparent image (alpha 0: the scene stays exact). Each case runs on an sRGB and
//! a non-sRGB 8-bit target, with dirty regions on and off; the dirty-region run then changes one
//! panel and checks the partially redrawn frame against the same equation.
//!
//! - `display_blend_matches_the_screen_equation`: the cases above.
//! - `linear_default_does_not_match_the_screen_equation`: the linear default on the sRGB target
//!   misses the equation by more than a byte (so the check above can tell the two apart).
//! - `display_blend_without_a_target_texture_falls_back`: on an sRGB target without the target
//!   texture the layer reports `display_fallback` and still draws.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use regia_core::math::Color;
use regia_quick::draw2d::{Draw2dBlendSpace, Draw2dFrame, Draw2dImage, Draw2dLayer, Draw2dList, PxRect};
use regia_render::{ImmediateImage, ImmediateImageFormat, RenderDevice};

/// One GPU test of this binary at a time (concurrent device create-and-drop live-locks the
/// NVIDIA driver, ADR-1438); declared before the device so the device drops first.
static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

const W: u32 = 512;
const H: u32 = 128;
/// Display values of the scene's stripes, 80 pixels each (the last one runs to the edge).
const STRIPES: [u8; 6] = [0, 10, 40, 100, 130, 255];

fn device() -> RenderDevice {
    RenderDevice::headless().expect("headless device (lavapipe)")
}

fn stripe(x: u32) -> u8 {
    STRIPES[((x / 80) as usize).min(STRIPES.len() - 1)]
}

/// One panel of the overlay: rows `y0..y1` across the whole width, `premul` the display values
/// premultiplied in display space and `alpha` the coverage, both 0..255.
#[derive(Clone, Copy)]
struct Panel {
    y0: u32,
    y1: u32,
    premul: [f64; 3],
    alpha: f64,
}

/// A panel drawn from an image of display color `rgb` (straight) at `alpha`, premultiplied in
/// display space on the CPU and stored as the image bytes.
fn image_panel(y0: u32, y1: u32, rgb: [u8; 3], alpha: u8) -> (Panel, ImmediateImage) {
    let p = rgb.map(|c| (f64::from(c) * f64::from(alpha) / 255.0).round());
    let bytes = [p[0] as u8, p[1] as u8, p[2] as u8, alpha];
    let image = ImmediateImage {
        width: 4,
        height: 4,
        format: ImmediateImageFormat::Rgba8SrgbPremultiplied,
        data: Arc::from(bytes.repeat(16)),
    };
    (
        Panel {
            y0,
            y1,
            premul: p,
            alpha: f64::from(alpha),
        },
        image,
    )
}

/// A panel drawn as a box of display color `rgb` at `alpha`.
fn box_panel(y0: u32, y1: u32, rgb: [u8; 3], alpha: u8) -> Panel {
    let a = f64::from(alpha) / 255.0;
    Panel {
        y0,
        y1,
        premul: rgb.map(|c| f64::from(c) * a),
        alpha: f64::from(alpha),
    }
}

/// The overlay of one frame, in draw order, and the list that draws it. `second` recolors the
/// box (the dirty-region update).
fn overlay(list: &mut Draw2dList, second: bool) -> Vec<Panel> {
    let (opaque, opaque_img) = image_panel(0, 8, [250, 20, 120], 255);
    let (warm, warm_img) = image_panel(8, 56, [200, 60, 30], 128);
    let (cool, cool_img) = image_panel(40, 88, [30, 90, 250], 200);
    let (clear, clear_img) = image_panel(120, 128, [255, 255, 255], 0);
    let box_rgb = if second { [250, 250, 10] } else { [40, 180, 220] };
    let box_a = if second { 160 } else { 90 };
    let boxed = box_panel(72, 120, box_rgb, box_a);
    list.begin_frame();
    if !second {
        // The images stay in their slots; uploading them again would redraw every tile.
        for (slot, image) in [opaque_img, warm_img, cool_img, clear_img]
            .into_iter()
            .enumerate()
        {
            list.set_image(Draw2dImage(slot as u8), image);
        }
    }
    let rect = |p: &Panel| PxRect::new(0.0, p.y0 as f32, W as f32, (p.y1 - p.y0) as f32);
    let uv = [0.0, 0.0, 1.0, 1.0];
    list.push_image(Draw2dImage(0), rect(&opaque), uv, Color::WHITE);
    list.push_image(Draw2dImage(1), rect(&warm), uv, Color::WHITE);
    list.push_box(
        rect(&boxed),
        Color::from_srgb_u8(box_rgb[0], box_rgb[1], box_rgb[2], box_a),
        0.0,
    );
    list.push_image(Draw2dImage(2), rect(&cool), uv, Color::WHITE);
    list.push_image(Draw2dImage(3), rect(&clear), uv, Color::WHITE);
    list.end_frame();
    vec![opaque, warm, boxed, cool, clear]
}

/// The screen equation on display values for pixel `(x, y)`: each panel over the scene in turn.
fn expected(panels: &[Panel], x: u32, y: u32) -> [f64; 3] {
    let mut c = [f64::from(stripe(x)); 3];
    for p in panels.iter().filter(|p| (p.y0..p.y1).contains(&y)) {
        for (i, v) in c.iter_mut().enumerate() {
            *v = p.premul[i] + *v * (1.0 - p.alpha / 255.0);
        }
    }
    c
}

fn target(device: &RenderDevice, format: wgpu::TextureFormat) -> wgpu::Texture {
    device.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("blend space target"),
        size: wgpu::Extent3d {
            width: W,
            height: H,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT
            | wgpu::TextureUsages::COPY_SRC
            | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    })
}

/// Writes the striped scene as stored bytes (display values on both 8-bit formats).
fn paint_scene(device: &RenderDevice, texture: &wgpu::Texture) {
    let mut bytes = Vec::with_capacity((W * H * 4) as usize);
    for _ in 0..H {
        for x in 0..W {
            let v = stripe(x);
            bytes.extend_from_slice(&[v, v, v, 255]);
        }
    }
    device.queue.write_texture(
        texture.as_image_copy(),
        &bytes,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(W * 4),
            rows_per_image: Some(H),
        },
        wgpu::Extent3d {
            width: W,
            height: H,
            depth_or_array_layers: 1,
        },
    );
}

/// One frame: paints the scene, draws `list` with `layer` (with the target texture when
/// `with_target`) and reads the pixels back.
fn frame(
    device: &RenderDevice,
    layer: &mut Draw2dLayer,
    list: &mut Draw2dList,
    format: wgpu::TextureFormat,
    with_target: bool,
) -> Vec<u8> {
    let texture = target(device, format);
    paint_scene(device, &texture);
    let view = texture.create_view(&Default::default());
    let mut encoder = device.device.create_command_encoder(&Default::default());
    let mut staged = Draw2dFrame::default();
    list.hand_over(&mut staged);
    let target = with_target.then_some(&texture);
    layer.draw_frame_with_target(device, &mut encoder, &view, target, format, W, H, &mut staged);
    readback(device, encoder, &texture)
}

fn readback(device: &RenderDevice, mut encoder: wgpu::CommandEncoder, texture: &wgpu::Texture) -> Vec<u8> {
    let row = W * 4;
    let padded = row.div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT) * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let buffer = device.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("blend space readback"),
        size: u64::from(padded) * u64::from(H),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    encoder.copy_texture_to_buffer(
        texture.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(padded),
                rows_per_image: Some(H),
            },
        },
        wgpu::Extent3d {
            width: W,
            height: H,
            depth_or_array_layers: 1,
        },
    );
    device.queue.submit([encoder.finish()]);
    let (tx, rx) = std::sync::mpsc::channel();
    buffer.slice(..).map_async(wgpu::MapMode::Read, move |r| {
        let _ = tx.send(r);
    });
    device
        .device
        .poll(wgpu::PollType::wait_indefinitely())
        .expect("poll");
    rx.recv().expect("map").expect("map ok");
    let mapped = buffer.slice(..).get_mapped_range().expect("mapped");
    let mut pixels = Vec::with_capacity((row * H) as usize);
    for y in 0..H as usize {
        let start = y * padded as usize;
        pixels.extend_from_slice(&mapped[start..start + row as usize]);
    }
    pixels
}

/// The largest difference, in output bytes, between `pixels` and the screen equation, and where.
fn worst(pixels: &[u8], panels: &[Panel]) -> (f64, u32, u32) {
    let mut out = (0.0, 0, 0);
    for y in 0..H {
        for x in 0..W {
            let i = ((y * W + x) * 4) as usize;
            let want = expected(panels, x, y);
            for (c, w) in want.iter().enumerate() {
                let d = (f64::from(pixels[i + c]) - w).abs();
                if d > out.0 {
                    out = (d, x, y);
                }
            }
        }
    }
    out
}

/// Rows covered by `alpha` 255 or `alpha` 0 panels only must come out exactly.
fn assert_exact_rows(pixels: &[u8], panels: &[Panel], label: &str) {
    for (y0, y1) in [(0u32, 8u32), (120, 128)] {
        for y in y0..y1 {
            for x in 0..W {
                let i = ((y * W + x) * 4) as usize;
                let want = expected(panels, x, y);
                for c in 0..3 {
                    assert_eq!(
                        f64::from(pixels[i + c]),
                        want[c],
                        "{label}: pixel ({x}, {y}) channel {c} must be exact (alpha 0 or 255)"
                    );
                }
            }
        }
    }
}

const FORMATS: [wgpu::TextureFormat; 2] = [
    wgpu::TextureFormat::Rgba8UnormSrgb,
    wgpu::TextureFormat::Rgba8Unorm,
];

#[test]
fn display_blend_matches_the_screen_equation() {
    let _serial = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    for format in FORMATS {
        for dirty_regions in [false, true] {
            let label = format!("{format:?} dirty_regions={dirty_regions}");
            let mut layer = Draw2dLayer::new();
            layer.set_dirty_regions(dirty_regions);
            layer.set_blend_space(Draw2dBlendSpace::DisplaySrgb);
            layer.warm(&device, format);
            let mut list = Draw2dList::new();

            let panels = overlay(&mut list, false);
            let pixels = frame(&device, &mut layer, &mut list, format, true);
            assert!(
                !layer.gpu_stats().display_fallback,
                "{label}: no fallback with a copyable target"
            );
            let (d, x, y) = worst(&pixels, &panels);
            eprintln!("{label}: first frame worst {d:.3} byte at ({x}, {y})");
            assert!(d <= 1.0, "{label}: first frame off by {d:.3} bytes at ({x}, {y})");
            assert_exact_rows(&pixels, &panels, &label);

            // Recolor the box only: with dirty regions on, the lower tile row redraws.
            let panels = overlay(&mut list, true);
            let pixels = frame(&device, &mut layer, &mut list, format, true);
            let tiles = layer.gpu_stats().tiles;
            if dirty_regions {
                assert!(
                    tiles.dirty_tiles > 0 && tiles.dirty_tiles < tiles.tiles,
                    "{label}: the box change redraws some tiles, not all ({tiles:?})"
                );
            }
            let (d, x, y) = worst(&pixels, &panels);
            eprintln!("{label}: updated frame worst {d:.3} byte at ({x}, {y})");
            assert!(
                d <= 1.0,
                "{label}: updated frame off by {d:.3} bytes at ({x}, {y})"
            );
            assert_exact_rows(&pixels, &panels, &label);
        }
    }
}

#[test]
fn linear_default_does_not_match_the_screen_equation() {
    let _serial = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let format = wgpu::TextureFormat::Rgba8UnormSrgb;
    let mut layer = Draw2dLayer::new();
    assert_eq!(layer.blend_space(), Draw2dBlendSpace::Linear);
    layer.warm(&device, format);
    let mut list = Draw2dList::new();
    let panels = overlay(&mut list, false);
    let pixels = frame(&device, &mut layer, &mut list, format, true);
    let (d, x, y) = worst(&pixels, &panels);
    eprintln!("linear default: worst {d:.3} byte at ({x}, {y})");
    assert!(
        d > 3.0,
        "the linear blend should miss the display equation, worst {d:.3}"
    );
}

#[test]
fn display_blend_without_a_target_texture_falls_back() {
    let _serial = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let format = wgpu::TextureFormat::Rgba8UnormSrgb;
    let mut layer = Draw2dLayer::new();
    layer.set_blend_space(Draw2dBlendSpace::DisplaySrgb);
    let mut list = Draw2dList::new();
    let panels = overlay(&mut list, false);
    let pixels = frame(&device, &mut layer, &mut list, format, false);
    assert!(layer.gpu_stats().display_fallback);
    // Still drawn: the opaque rows are exact in either space.
    let i = (2 * W * 4) as usize;
    let want = expected(&panels, 0, 2);
    assert_eq!(f64::from(pixels[i]), want[0]);
    // A copyable target clears the flag on the next frame.
    overlay(&mut list, false);
    frame(&device, &mut layer, &mut list, format, true);
    assert!(!layer.gpu_stats().display_fallback);
}
