// SPDX-License-Identifier: MPL-2.0
//! `regia_quick::draw2d` on the GPU (headless; lavapipe in CI): a fixed HUD tile drawn by the
//! instanced [`Draw2dLayer`] matches the CPU reference rasterization of the same list
//! ([`regia_quick::draw2d::reference`]), segment edges are anti-aliased, and once `warm()` ran the
//! first frame creates no GPU object.
//!
//! Tolerance of the tile compare (stated, not tuned per run): every channel of at least 99.5 % of
//! the pixels is within 3/255 of the reference (8-bit storage rounds once per blend on both sides),
//! and no pixel is off by more than 40/255 (a rasterizer may place an edge pixel's sample on the
//! other side of a quad edge). TODO: a golden `goldens/draw2d_hud_tile.png` from this render on the
//! lavapipe reference, and the PNG compare.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_core::math::{Color, Vec2};
use regia_quick::draw2d::{Draw2dImage, Draw2dLayer, Draw2dList, PxRect, reference};
use regia_render::{ImmediateImage, ImmediateImageFormat, RenderDevice};
use regia_ui::Localization;
use regia_ui::text::{Text, TextSpan, TextStyle, TextSystem};

/// One GPU test of this binary at a time: each test opens its own headless device, and concurrent
/// device create-and-drop in one process live-locks the NVIDIA driver (ADR-1438, ADR-1439). Held for
/// the whole test body, declared before the device so the device drops first (ADR-11276).
static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

const W: u32 = 256;
const H: u32 = 128;
const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;

fn device() -> RenderDevice {
    RenderDevice::headless().expect("headless device (lavapipe)")
}

fn target(device: &RenderDevice, format: wgpu::TextureFormat) -> wgpu::Texture {
    device.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("draw2d test target"),
        size: wgpu::Extent3d {
            width: W,
            height: H,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    })
}

/// Clears `texture` to `clear` (RGBA8 as stored), draws `list` with `layer`, and reads it back.
fn render(
    device: &RenderDevice,
    layer: &mut Draw2dLayer,
    list: &mut Draw2dList,
    format: wgpu::TextureFormat,
    clear: [u8; 4],
) -> Vec<u8> {
    let texture = target(device, format);
    let view = texture.create_view(&Default::default());
    let mut encoder = device.device.create_command_encoder(&Default::default());
    let decode = |v: u8| {
        let v = f64::from(v) / 255.0;
        if format.is_srgb() {
            if v <= 0.040_45 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        } else {
            v
        }
    };
    {
        let _clear = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("draw2d test clear"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color {
                        r: decode(clear[0]),
                        g: decode(clear[1]),
                        b: decode(clear[2]),
                        a: f64::from(clear[3]) / 255.0,
                    }),
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
    }
    layer.draw_list(device, &mut encoder, &view, format, W, H, list);
    readback(device, encoder, &texture)
}

fn readback(device: &RenderDevice, mut encoder: wgpu::CommandEncoder, texture: &wgpu::Texture) -> Vec<u8> {
    let row = W * 4;
    let padded = row.div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT) * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let buffer = device.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("draw2d readback"),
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

/// A 16 × 16 icon: a premultiplied amber diamond on transparent texels.
fn icon() -> ImmediateImage {
    let mut data = vec![0u8; 16 * 16 * 4];
    for y in 0..16i32 {
        for x in 0..16i32 {
            if (x - 8).abs() + (y - 8).abs() <= 6 {
                let i = ((y * 16 + x) * 4) as usize;
                data[i..i + 4].copy_from_slice(&[255, 176, 32, 255]);
            }
        }
    }
    ImmediateImage {
        width: 16,
        height: 16,
        format: ImmediateImageFormat::Rgba8SrgbPremultiplied,
        data: data.into(),
    }
}

const ICON: Draw2dImage = Draw2dImage(0);

/// The fixed HUD tile: a translucent rounded panel, a health bar with its frame, a crosshair and a
/// diagonal pointer (segments), a ring, a halo, a gradient strip, an icon and a line of text.
fn hud_tile(list: &mut Draw2dList, fonts: &mut TextSystem) {
    let loc = Localization::default();
    let text = Text {
        spans: vec![TextSpan::lit("SCORE 1280").with_style(TextStyle {
            font_px: 14.0,
            ..Default::default()
        })],
        ..Default::default()
    };
    let shaped = fonts.shape(&text, 1.0, None, &loc);
    list.begin_frame();
    list.push_box(
        PxRect::new(4.0, 4.0, 248.0, 120.0),
        Color::from_srgb_u8(16, 20, 28, 200),
        10.0,
    );
    list.push_outline(
        PxRect::new(12.0, 84.0, 140.0, 16.0),
        Color::from_srgb_u8(220, 220, 220, 255),
        3.0,
        1.5,
    );
    list.push_box(
        PxRect::new(14.0, 86.0, 96.5, 12.0),
        Color::from_srgb_u8(64, 210, 96, 255),
        2.0,
    );
    list.push_segment(
        Vec2::new(200.0, 40.0),
        Vec2::new(232.0, 40.0),
        2.0,
        Color::from_srgb_u8(255, 255, 255, 230),
    );
    list.push_segment(
        Vec2::new(216.0, 24.0),
        Vec2::new(216.0, 56.0),
        2.0,
        Color::from_srgb_u8(255, 255, 255, 230),
    );
    list.push_round_segment(
        Vec2::new(170.0, 110.0),
        Vec2::new(236.0, 72.3),
        3.0,
        Color::from_srgb_u8(255, 80, 64, 255),
    );
    list.push_outline(
        PxRect::new(196.0, 20.0, 40.0, 40.0),
        Color::from_srgb_u8(120, 200, 255, 160),
        20.0,
        2.0,
    );
    list.push_image(
        ICON,
        PxRect::new(14.0, 14.0, 16.0, 16.0),
        [0.0, 0.0, 1.0, 1.0],
        Color::WHITE,
    );
    list.push_text(
        fonts,
        &shaped,
        Vec2::new(36.0, 14.0),
        Color::from_srgb_u8(240, 240, 240, 255),
    );
    // A halo (a soft disc) and a gradient strip.
    list.push_soft_box(
        PxRect::new(150.0, 30.0, 30.0, 30.0),
        Color::from_srgb_u8(80, 160, 255, 200),
        15.0,
        10.0,
    );
    list.push_gradient_box(
        PxRect::new(120.0, 104.0, 120.0, 8.0),
        Color::from_srgb_u8(255, 64, 32, 255),
        Color::from_srgb_u8(32, 64, 255, 64),
        2.0,
        true,
    );
    list.set_clip(Some(PxRect::new(12.0, 50.0, 60.0, 20.0)));
    list.push_box(
        PxRect::new(0.0, 40.0, 200.0, 40.0),
        Color::from_srgb_u8(255, 255, 0, 120),
        0.0,
    );
    list.set_clip(None);
    list.end_frame();
}

#[test]
fn draw2d_matches_the_golden_hud_tile() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let mut fonts = TextSystem::embedded_only();
    let mut list = Draw2dList::new();
    let image = icon();
    list.set_image(ICON, image.clone());
    hud_tile(&mut list, &mut fonts);
    assert!(
        list.stats().glyphs > 5,
        "the text shaped glyphs: {:?}",
        list.stats()
    );

    let clear = [10, 12, 18, 255];
    let mut expected = vec![0u8; (W * H * 4) as usize];
    for p in expected.as_chunks_mut::<4>().0 {
        *p = clear;
    }
    reference::rasterize(&list, &[Some(&image)], &mut expected, W, H, FORMAT.is_srgb());

    let mut layer = Draw2dLayer::new();
    layer.warm(&device, FORMAT);
    let got = render(&device, &mut layer, &mut list, FORMAT, clear);

    let mut off = 0usize;
    let mut worst = 0u8;
    for (g, e) in got.as_chunks::<4>().0.iter().zip(expected.as_chunks::<4>().0) {
        let d = (0..4).map(|c| g[c].abs_diff(e[c])).max().unwrap_or(0);
        worst = worst.max(d);
        if d > 3 {
            off += 1;
        }
    }
    let total = (W * H) as usize;
    if regia_core::brand::env_var_os("REGIA_QUICK_OUT").is_some() {
        let dir = std::path::PathBuf::from(regia_core::brand::env_var_os("REGIA_QUICK_OUT").unwrap());
        std::fs::create_dir_all(&dir).expect("review dir");
        image::RgbaImage::from_raw(W, H, got.clone())
            .unwrap()
            .save(dir.join("draw2d_hud_tile.png"))
            .unwrap();
        image::RgbaImage::from_raw(W, H, expected.clone())
            .unwrap()
            .save(dir.join("draw2d_hud_tile_reference.png"))
            .unwrap();
    }
    assert!(
        off * 200 <= total,
        "{off} of {total} pixels differ by more than 3/255 (worst {worst})"
    );
    assert!(worst <= 40, "worst channel difference {worst}/255");
    // Not a blank frame: the tile holds the panel, the bar, the text and the icon.
    let colours: std::collections::HashSet<[u8; 4]> = got.as_chunks::<4>().0.iter().copied().collect();
    assert!(colours.len() > 40, "only {} distinct colours", colours.len());
    let at = |x: u32, y: u32| {
        let i = ((y * W + x) * 4) as usize;
        [got[i], got[i + 1], got[i + 2]]
    };
    let bar = at(50, 92);
    assert!(bar[1] > 150 && bar[0] < 120, "the health bar is green: {bar:?}");
    let icon_px = at(22, 22);
    assert!(
        icon_px[0] > 200 && icon_px[2] < 100,
        "the icon is amber: {icon_px:?}"
    );
    let clipped = at(100, 60);
    let inside = at(40, 60);
    assert!(
        inside[0] > clipped[0] + 40,
        "the clip keeps the yellow box inside it: {inside:?} vs {clipped:?}"
    );
}

#[test]
fn segment_edges_are_antialiased() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let mut list = Draw2dList::new();
    list.begin_frame();
    // A shallow diagonal: its long edges cross pixel rows at every fraction.
    list.push_segment(Vec2::new(20.0, 30.0), Vec2::new(230.0, 90.0), 4.0, Color::WHITE);
    list.end_frame();
    let mut layer = Draw2dLayer::new();
    layer.warm(&device, format);
    let got = render(&device, &mut layer, &mut list, format, [0, 0, 0, 0]);
    let alpha: Vec<u8> = got.as_chunks::<4>().0.iter().map(|p| p[3]).collect();
    let partial = alpha.iter().filter(|a| **a > 0 && **a < 255).count();
    let full = alpha.iter().filter(|a| **a == 255).count();
    assert!(full > 400, "the segment's core is opaque: {full} pixels");
    // Every column the segment crosses has partly covered pixels on both long edges.
    assert!(
        partial > 2 * 180,
        "{partial} edge pixels with coverage strictly between 0 and 1"
    );
    for x in 40..210u32 {
        let column: Vec<u8> = (0..H).map(|y| alpha[(y * W + x) as usize]).collect();
        let first = column
            .iter()
            .position(|a| *a > 0)
            .expect("the segment crosses the column");
        assert!(
            column[first] < 255,
            "column {x}: the top edge pixel is fully covered (no anti-aliasing)"
        );
        let last = column
            .iter()
            .rposition(|a| *a > 0)
            .expect("the segment crosses the column");
        assert!(
            column[last] < 255,
            "column {x}: the bottom edge pixel is fully covered"
        );
    }
    // The CPU reference agrees on the coverage.
    let mut expected = vec![0u8; (W * H * 4) as usize];
    reference::rasterize(&list, &[], &mut expected, W, H, false);
    let worst = got
        .iter()
        .zip(&expected)
        .map(|(g, e)| g.abs_diff(*e))
        .max()
        .unwrap_or(0);
    assert!(worst <= 3, "GPU and reference coverage differ by {worst}/255");
}

/// KI-AU-002 (ADR-10238): filled triangles (both windings, a thin sliver, a clipped one) and a
/// radial-gradient halo drawn by the layer match the CPU reference.
#[test]
fn triangles_and_radial_gradients_match_the_reference() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let mut list = Draw2dList::new();
    list.begin_frame();
    list.push_triangle(
        Vec2::new(10.0, 10.0),
        Vec2::new(70.0, 20.5),
        Vec2::new(25.3, 90.0),
        Color::from_srgb_u8(255, 200, 40, 255),
    );
    list.push_triangle(
        Vec2::new(80.0, 100.0),
        Vec2::new(120.0, 12.0),
        Vec2::new(90.0, 40.0),
        Color::from_srgb_u8(80, 220, 255, 180),
    );
    list.push_triangle(
        Vec2::new(130.0, 10.0),
        Vec2::new(250.0, 14.0),
        Vec2::new(131.0, 13.0),
        Color::WHITE,
    );
    list.set_clip(Some(PxRect::new(140.0, 30.0, 40.0, 40.0)));
    list.push_triangle(
        Vec2::new(130.0, 20.0),
        Vec2::new(200.0, 50.0),
        Vec2::new(130.0, 80.0),
        Color::from_srgb_u8(255, 60, 60, 255),
    );
    list.set_clip(None);
    list.push_radial_gradient_box(
        PxRect::new(180.0, 60.0, 64.0, 64.0),
        Color::from_srgb_u8(255, 255, 220, 255),
        Color::from_srgb_u8(255, 120, 0, 0),
        32.0,
    );
    list.end_frame();
    let stats = list.stats();
    assert_eq!((stats.triangles, stats.boxes), (4, 1), "{stats:?}");

    let mut layer = Draw2dLayer::new();
    layer.warm(&device, format);
    let got = render(&device, &mut layer, &mut list, format, [0, 0, 0, 0]);
    let mut expected = vec![0u8; (W * H * 4) as usize];
    reference::rasterize(&list, &[], &mut expected, W, H, false);
    let mut off = 0usize;
    let mut worst = 0u8;
    for (g, e) in got.as_chunks::<4>().0.iter().zip(expected.as_chunks::<4>().0) {
        let d = (0..4).map(|c| g[c].abs_diff(e[c])).max().unwrap_or(0);
        worst = worst.max(d);
        if d > 3 {
            off += 1;
        }
    }
    let total = (W * H) as usize;
    // The same stated tolerance as the HUD tile compare (module docs).
    assert!(
        off * 200 <= total,
        "{off} of {total} pixels differ by more than 3/255 (worst {worst})"
    );
    assert!(worst <= 40, "worst channel difference {worst}/255");
    let alpha = |x: u32, y: u32| got[((y * W + x) * 4 + 3) as usize];
    let red = |x: u32, y: u32| got[((y * W + x) * 4) as usize];
    assert_eq!(alpha(30, 30), 255, "inside the first triangle");
    assert_eq!(alpha(5, 50), 0, "outside the first triangle");
    assert_eq!(
        alpha(135, 50),
        0,
        "the clip removes the red triangle left of x = 140"
    );
    assert_eq!(alpha(150, 50), 255, "inside the clip the red triangle is drawn");
    // The halo is opaque and bright at its centre and transparent at its rim.
    assert!(alpha(212, 92) > 240 && red(212, 92) > 240, "{}", alpha(212, 92));
    assert!(alpha(181, 92) < 20, "rim {}", alpha(181, 92));
    assert!(alpha(196, 92) > alpha(188, 92), "fades outward");
    // The sliver's long edges are anti-aliased: about one partly covered pixel per column on
    // each of them.
    let partial = (130..250u32)
        .flat_map(|x| (8..17u32).map(move |y| (x, y)))
        .filter(|&(x, y)| (1..255).contains(&alpha(x, y)))
        .count();
    assert!(partial > 100, "{partial} partly covered sliver pixels");
}

/// Collinear triangle corners (horizontal, coincident, diagonal) draw nothing in `draw2d.wgsl`
/// even when the collapsed edge crosses pixel centres (ADR-10238, ADR-13967).
#[test]
fn degenerate_triangles_through_pixel_centers_draw_nothing_on_gpu() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let mut list = Draw2dList::new();
    list.begin_frame();
    list.push_triangle(
        Vec2::new(2.0, 10.5),
        Vec2::new(20.0, 10.5),
        Vec2::new(40.0, 10.5),
        Color::WHITE,
    );
    list.push_triangle(
        Vec2::new(10.5, 30.5),
        Vec2::new(10.5, 30.5),
        Vec2::new(10.5, 30.5),
        Color::WHITE,
    );
    list.push_triangle(
        Vec2::new(2.5, 42.5),
        Vec2::new(10.5, 50.5),
        Vec2::new(18.5, 58.5),
        Color::WHITE,
    );
    list.end_frame();
    assert_eq!(list.stats().triangles, 3);

    let mut layer = Draw2dLayer::new();
    layer.warm(&device, format);
    let got = render(&device, &mut layer, &mut list, format, [0, 0, 0, 0]);
    let alpha = |x: u32, y: u32| got[((y * W + x) * 4 + 3) as usize];
    let samples = [
        (10, 10, "horizontal"),
        (10, 30, "coincident"),
        (10, 50, "diagonal"),
    ];
    let painted: Vec<_> = samples
        .iter()
        .filter(|s| alpha(s.0, s.1) != 0)
        .map(|s| (s.2, alpha(s.0, s.1)))
        .collect();
    assert!(
        painted.is_empty(),
        "GPU draw2d.wgsl painted degenerate triangles: {painted:?}"
    );
    let any_painted = got.as_chunks::<4>().0.iter().filter(|p| p[3] != 0).count();
    assert_eq!(
        any_painted, 0,
        "{any_painted} pixels painted by degenerate triangles"
    );
}

#[test]
fn the_first_frame_after_warm_creates_nothing() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let mut fonts = TextSystem::embedded_only();
    let mut list = Draw2dList::new();
    let mut layer = Draw2dLayer::new();
    layer.warm(&device, FORMAT);
    let warmed = layer.gpu_stats();
    assert!(warmed.pipelines >= 1 && warmed.textures >= 1, "{warmed:?}");
    hud_tile(&mut list, &mut fonts);
    let _ = render(&device, &mut layer, &mut list, FORMAT, [0, 0, 0, 255]);
    let first = layer.gpu_stats();
    assert_eq!(
        first.pipelines, warmed.pipelines,
        "a pipeline was built on the first frame"
    );
    assert_eq!(
        first.buffers, warmed.buffers,
        "a buffer was created on the first frame"
    );
    assert_eq!(
        first.textures, warmed.textures,
        "a texture was created on the first frame"
    );
    assert!(first.bytes_uploaded > 0, "the first frame uploaded its instances");
    // Steady frames upload the instances (and nothing else) and create nothing.
    for _ in 0..3 {
        hud_tile(&mut list, &mut fonts);
        let _ = render(&device, &mut layer, &mut list, FORMAT, [0, 0, 0, 255]);
    }
    let steady = layer.gpu_stats();
    assert_eq!(
        (steady.pipelines, steady.buffers, steady.textures),
        (first.pipelines, first.buffers, first.textures)
    );
    assert_eq!(
        steady.bytes_uploaded,
        u64::from(list.stats().instances) * Draw2dList::INSTANCE_BYTES,
        "a steady frame uploads only its instances: {steady:?}"
    );
}

/// Window-scoped overlay rendering paints each window's per-window 2D list on that window only,
/// paints the unscoped list on the primary window only, and leaves an empty secondary window
/// untouched (both with dirty regions on and with dirty regions off; ADR-13679).
#[test]
fn per_window_overlay_paints_each_window_and_unscoped_on_primary_only() {
    use regia_app::prelude::*;
    use regia_quick::draw2d::{Draw2d, Draw2dPlugin, Draw2dSettings};
    use regia_render::draw2d_windows::Draw2dWindowId;
    use regia_render::{WindowOverlay, clear_to_pixels_format_for_window};

    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let (w, h) = (64u32, 64u32);
    let win_a = Draw2dWindowId::from_raw(101);
    let win_b = Draw2dWindowId::from_raw(202);
    let win_c = Draw2dWindowId::from_raw(303);

    let pixel = |rgba: &[u8], x: u32, y: u32| -> [u8; 4] {
        let i = ((y * w + x) * 4) as usize;
        [rgba[i], rgba[i + 1], rgba[i + 2], rgba[i + 3]]
    };

    for dirty_regions in [false, true] {
        let mut app = App::new();
        app.insert_resource(WindowOverlay::default())
            .insert_resource(Draw2dSettings {
                dirty_regions,
                ..Default::default()
            })
            .add_plugins(Draw2dPlugin)
            .add_systems(Update, move |mut draw: ResMut<Draw2d>| {
                // Unscoped green box in top-left quadrant (0..20, 0..20).
                draw.push_box(PxRect::new(0.0, 0.0, 20.0, 20.0), Color::rgb(0.0, 1.0, 0.0), 0.0);
                // Window A red box in top-right quadrant (32..56, 0..20).
                draw.draw_for_window(win_a).push_box(
                    PxRect::new(32.0, 0.0, 24.0, 20.0),
                    Color::rgb(1.0, 0.0, 0.0),
                    0.0,
                );
                // Window B blue box in bottom-left quadrant (0..20, 32..56).
                draw.draw_for_window(win_b).push_box(
                    PxRect::new(0.0, 32.0, 20.0, 24.0),
                    Color::rgb(0.0, 0.0, 1.0),
                    0.0,
                );
            });
        app.finish_plugins();
        app.update();

        let overlay = app.world().resource::<WindowOverlay>();
        let clear = [0.0, 0.0, 0.0, 1.0];

        // Primary window A: gets unscoped (green) + win_a (red), no win_b (blue).
        let px_a =
            clear_to_pixels_format_for_window(&device, clear, w, h, FORMAT, Some(overlay), win_a, true)
                .expect("render primary window A");
        let a_unscoped = pixel(&px_a, 10, 10);
        let a_own = pixel(&px_a, 44, 10);
        let a_other = pixel(&px_a, 10, 44);
        assert!(
            a_unscoped[1] > 200 && a_unscoped[0] < 10 && a_unscoped[2] < 10,
            "dirty={dirty_regions}: primary window A should paint unscoped green, got {a_unscoped:?}"
        );
        assert!(
            a_own[0] > 200 && a_own[1] < 10 && a_own[2] < 10,
            "dirty={dirty_regions}: primary window A should paint its red box, got {a_own:?}"
        );
        assert!(
            a_other[0] < 10 && a_other[1] < 10 && a_other[2] < 10,
            "dirty={dirty_regions}: primary window A must not paint window B's blue box, got {a_other:?}"
        );

        // Secondary window B: gets win_b (blue) ONLY, no unscoped (green) and no win_a (red).
        let px_b =
            clear_to_pixels_format_for_window(&device, clear, w, h, FORMAT, Some(overlay), win_b, false)
                .expect("render secondary window B");
        let b_unscoped = pixel(&px_b, 10, 10);
        let b_other = pixel(&px_b, 44, 10);
        let b_own = pixel(&px_b, 10, 44);
        assert!(
            b_unscoped[0] < 10 && b_unscoped[1] < 10 && b_unscoped[2] < 10,
            "dirty={dirty_regions}: secondary window B must not paint unscoped green, got {b_unscoped:?}"
        );
        assert!(
            b_other[0] < 10 && b_other[1] < 10 && b_other[2] < 10,
            "dirty={dirty_regions}: secondary window B must not paint window A's red box, got {b_other:?}"
        );
        assert!(
            b_own[2] > 200 && b_own[0] < 10 && b_own[1] < 10,
            "dirty={dirty_regions}: secondary window B should paint its blue box, got {b_own:?}"
        );

        // Secondary window C (no submissions): stays clear black everywhere.
        let px_c =
            clear_to_pixels_format_for_window(&device, clear, w, h, FORMAT, Some(overlay), win_c, false)
                .expect("render empty secondary window C");
        for (label, pos) in [("unscoped", (10, 10)), ("win_a", (44, 10)), ("win_b", (10, 44))] {
            let p = pixel(&px_c, pos.0, pos.1);
            assert!(
                p[0] < 10 && p[1] < 10 && p[2] < 10,
                "dirty={dirty_regions}: empty window C must stay clear at {label}, got {p:?}"
            );
        }
    }
}

/// A round segment whose ends meet is a disc as wide as the line; a butt one has no area. The GPU
/// and the reference agree, and a segment shorter than a pixel keeps its width.
#[test]
fn segments_with_no_length_are_a_disc_or_nothing() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let mut list = Draw2dList::new();
    list.begin_frame();
    let at = Vec2::new(40.5, 40.5);
    list.push_round_segment(at, at, 20.0, Color::WHITE);
    list.push_segment(Vec2::new(120.5, 40.5), Vec2::new(120.5, 40.5), 20.0, Color::WHITE);
    let near = Vec2::new(200.5, 40.5);
    list.push_round_segment(near, near + Vec2::new(0.0, 2.0e-5), 20.0, Color::WHITE);
    list.end_frame();
    let mut expected = vec![0u8; (W * H * 4) as usize];
    reference::rasterize(&list, &[], &mut expected, W, H, true);
    let mut layer = Draw2dLayer::default();
    let drawn = render(&device, &mut layer, &mut list, FORMAT, [0; 4]);
    for (name, pixels) in [("reference", &expected), ("gpu", &drawn)] {
        let alpha = |x: u32, y: u32| pixels[((y * W + x) * 4 + 3) as usize];
        for centre in [40, 200] {
            assert_eq!(alpha(centre, 40), 255, "{name}: the disc at {centre}");
            for (dx, dy) in [(8, 0), (0, 8), (5, 5)] {
                assert_eq!(
                    alpha(centre + dx, 40 + dy),
                    255,
                    "{name}: inside {centre}+{dx},{dy}"
                );
            }
            for (dx, dy) in [(12, 0), (0, 12), (9, 9)] {
                assert_eq!(
                    alpha(centre + dx, 40 + dy),
                    0,
                    "{name}: outside {centre}+{dx},{dy}"
                );
            }
        }
        let butt = (100..141).flat_map(|x| (20..61).map(move |y| (x, y)));
        assert!(
            butt.into_iter().all(|(x, y)| alpha(x, y) == 0),
            "{name}: a butt dot"
        );
    }
    let off = expected
        .iter()
        .zip(&drawn)
        .filter(|(a, b)| a.abs_diff(**b) > 3)
        .count();
    assert_eq!(off, 0, "channels where the GPU and the reference differ");
}
