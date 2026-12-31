// SPDX-License-Identifier: MPL-2.0
//! Glyphs on every atlas page reach the screen. Small and large text live on different pages
//! (one texture-array layer each), so a page past the first that is not uploaded or not sampled
//! leaves whole text sizes invisible while everything else looks right.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_render::RenderDevice;
use regia_ui::atlas::PAGE_SIZE;
use regia_ui::draw::{TextureRef, UiQuad};
use regia_ui::text::{Text, TextSpan, TextStyle, TextSystem};
use regia_ui::{Localization, UiColor, UiRenderer};

fn readback_ui(device: &RenderDevice, renderer: &mut UiRenderer, width: u32, height: u32) -> Vec<u8> {
    let format = wgpu::TextureFormat::Rgba8UnormSrgb;
    let size = wgpu::Extent3d {
        width,
        height,
        depth_or_array_layers: 1,
    };
    let texture = device.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("ui golden"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    let row = width * 4;
    let padded_row = row.div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT) * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let buffer = device.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("ui golden readback"),
        size: u64::from(padded_row) * u64::from(height),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = device
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("ui golden"),
        });
    {
        let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("clear"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color {
                        r: 0.06,
                        g: 0.08,
                        b: 0.1,
                        a: 1.0,
                    }),
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
    }
    renderer.draw(device, &mut encoder, &view, format, width, height);
    encoder.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture: &texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(padded_row),
                rows_per_image: Some(height),
            },
        },
        size,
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
    let mut pixels = Vec::with_capacity((row * height) as usize);
    for y in 0..height as usize {
        let start = y * padded_row as usize;
        pixels.extend_from_slice(&mapped[start..start + row as usize]);
    }
    drop(mapped);
    buffer.unmap();
    pixels
}

const SIZES: [f32; 4] = [28.0, 12.0, 48.0, 90.0];
const ROW: u32 = 120;

/// Quads of one line of text per entry of `sizes`, each in its own `ROW`-high strip.
fn lines(renderer: &mut UiRenderer, sys: &mut TextSystem, sizes: &[f32]) -> (Vec<UiQuad>, Vec<u32>) {
    let loc = Localization::default();
    let mut quads = Vec::new();
    let mut pages = Vec::new();
    for (row, px) in sizes.iter().enumerate() {
        let text = Text {
            spans: vec![TextSpan::lit("Play Mm").with_style(TextStyle {
                font_px: *px,
                color: UiColor::WHITE,
                ..Default::default()
            })],
            ..Default::default()
        };
        for glyph in &sys.shape(&text, 1.0, None, &loc).glyphs {
            let key = glyph.cache_key;
            let Some((place, offset)) = renderer.atlas_mut().get_or_insert(key, || sys.glyph_image(key))
            else {
                continue;
            };
            pages.push(place.page);
            let page = PAGE_SIZE as f32;
            let at = [
                8.0 + (glyph.pen[0] + offset[0]) as f32,
                (row as u32 * ROW) as f32 + (glyph.pen[1] + offset[1]) as f32,
            ];
            quads.push(UiQuad {
                size: [place.rect[2] as f32, place.rect[3] as f32],
                uv: [
                    place.rect[0] as f32 / page,
                    place.rect[1] as f32 / page,
                    (place.rect[0] + place.rect[2]) as f32 / page,
                    (place.rect[1] + place.rect[3]) as f32 / page,
                ],
                texture: TextureRef::MonoAtlas(place.page),
                z: 1.0,
                ..UiQuad::fill(at, [1.0, 1.0], glyph.color)
            });
        }
    }
    pages.sort_unstable();
    pages.dedup();
    (quads, pages)
}

/// Bright pixels in each `ROW`-high strip.
fn bright(pixels: &[u8], width: u32, rows: usize) -> Vec<usize> {
    let strip = (width * ROW * 4) as usize;
    (0..rows)
        .map(|r| {
            pixels[r * strip..(r + 1) * strip]
                .chunks_exact(4)
                .filter(|p| p[1] > 150)
                .count()
        })
        .collect()
}

#[test]
fn text_of_every_size_is_drawn() {
    let device = RenderDevice::headless().expect("GPU adapter");
    let mut sys = TextSystem::embedded_only();
    let mut renderer = UiRenderer::default();
    let (width, height) = (640, ROW * SIZES.len() as u32);
    let (quads, pages) = lines(&mut renderer, &mut sys, &SIZES);
    assert!(
        pages.len() >= 3,
        "the sizes must land on different pages: {pages:?}"
    );
    renderer.set_quads(quads);
    let found = bright(
        &readback_ui(&device, &mut renderer, width, height),
        width,
        SIZES.len(),
    );
    assert!(
        found.iter().all(|&n| n > 20),
        "bright pixels per size {SIZES:?}: {found:?}"
    );
}

#[test]
fn text_on_a_page_added_after_the_first_draw_is_drawn() {
    let device = RenderDevice::headless().expect("GPU adapter");
    let mut sys = TextSystem::embedded_only();
    let mut renderer = UiRenderer::default();
    let (width, height) = (640, ROW * SIZES.len() as u32);
    for n in 1..=SIZES.len() {
        let (quads, _) = lines(&mut renderer, &mut sys, &SIZES[..n]);
        renderer.set_quads(quads);
        let found = bright(&readback_ui(&device, &mut renderer, width, height), width, n);
        assert!(found.iter().all(|&c| c > 20), "after adding size {n}: {found:?}");
    }
}
