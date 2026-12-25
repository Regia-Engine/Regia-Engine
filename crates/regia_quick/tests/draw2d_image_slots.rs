// SPDX-License-Identifier: MPL-2.0
//! `regia_quick::draw2d` image slots on the GPU (headless; lavapipe in CI): a layer fills sixteen
//! slots and draws each once, with dirty regions off and on; image draws keep list order when the
//! bound slot changes between them; refilling one slot leaves the others as they were.
//!
//! Tolerance (stated, not tuned per run): a solid opaque image texel is decoded from sRGB, blended
//! over black and encoded to sRGB again, so a cell centre is within 2/255 of the image's stored
//! value per channel.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashSet;

use regia_core::math::Color;
use regia_quick::draw2d::{Draw2dImage, Draw2dLayer, Draw2dList, IMAGE_SLOTS, PxRect, reference};
use regia_render::{ImmediateImage, ImmediateImageFormat, RenderDevice};

/// One GPU test of this binary at a time: each test opens its own headless device, and concurrent
/// device create-and-drop in one process live-locks the NVIDIA driver (ADR-1438, ADR-1439). Held for
/// the whole test body, declared before the device so the device drops first (ADR-11276).
static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

const W: u32 = 256;
const H: u32 = 128;
const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;
/// Sixteen cells: four columns of 64 px by four rows of 32 px.
const CELL_W: f32 = 64.0;
const CELL_H: f32 = 32.0;
const SLOTS: u8 = 16;

fn device() -> RenderDevice {
    RenderDevice::headless().expect("headless device (lavapipe)")
}

/// A distinct opaque colour per slot, stored sRGB-encoded.
fn slot_colour(slot: u8) -> [u8; 4] {
    [
        20 + 70 * (slot & 3),
        20 + 70 * ((slot >> 2) & 3),
        240 - 13 * slot,
        255,
    ]
}

/// A 4 × 4 image of one opaque colour.
fn solid(rgba: [u8; 4]) -> ImmediateImage {
    ImmediateImage {
        width: 4,
        height: 4,
        format: ImmediateImageFormat::Rgba8SrgbPremultiplied,
        data: rgba.repeat(16).into(),
    }
}

fn cell(slot: u8) -> PxRect {
    let (col, row) = (f32::from(slot % 4), f32::from(slot / 4));
    PxRect::new(
        col * CELL_W + 8.0,
        row * CELL_H + 4.0,
        CELL_W - 16.0,
        CELL_H - 8.0,
    )
}

fn centre(slot: u8) -> (u32, u32) {
    let r = cell(slot);
    ((r.x + r.w * 0.5) as u32, (r.y + r.h * 0.5) as u32)
}

fn pixel(pixels: &[u8], (x, y): (u32, u32)) -> [u8; 4] {
    let i = ((y * W + x) * 4) as usize;
    [pixels[i], pixels[i + 1], pixels[i + 2], pixels[i + 3]]
}

fn near(a: [u8; 4], b: [u8; 4], tolerance: u8) -> bool {
    a.iter().zip(&b).all(|(x, y)| x.abs_diff(*y) <= tolerance)
}

/// Clears a fresh target to opaque black, draws `list` with `layer` and reads it back.
fn render(device: &RenderDevice, layer: &mut Draw2dLayer, list: &mut Draw2dList) -> Vec<u8> {
    let texture = device.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("draw2d image slots target"),
        size: wgpu::Extent3d {
            width: W,
            height: H,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: FORMAT,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = texture.create_view(&Default::default());
    let mut encoder = device.device.create_command_encoder(&Default::default());
    {
        let _clear = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("draw2d image slots clear"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
    }
    layer.draw_list(device, &mut encoder, &view, FORMAT, W, H, list);
    let row = W * 4;
    let padded = row.div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT) * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let buffer = device.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("draw2d image slots readback"),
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

/// Fills every slot with its colour and draws each slot once, in its own cell.
fn sixteen_slots(list: &mut Draw2dList) -> Vec<ImmediateImage> {
    let images: Vec<ImmediateImage> = (0..SLOTS).map(|s| solid(slot_colour(s))).collect();
    list.begin_frame();
    for (slot, image) in (0..SLOTS).zip(&images) {
        list.try_set_image(Draw2dImage(slot), image.clone())
            .expect("slots 0..16 exist");
        list.try_push_image(Draw2dImage(slot), cell(slot), [0.0, 0.0, 1.0, 1.0], Color::WHITE)
            .expect("slots 0..16 exist");
    }
    list.end_frame();
    images
}

#[test]
fn a_layer_draws_sixteen_image_slots_in_sixteen_distinct_colours() {
    let _serial = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    const { assert!(IMAGE_SLOTS >= SLOTS as usize) };
    let device = device();
    for dirty_regions in [false, true] {
        let mut layer = Draw2dLayer::new();
        layer.set_dirty_regions(dirty_regions);
        layer.warm(&device, FORMAT);
        let mut list = Draw2dList::new();
        let images = sixteen_slots(&mut list);
        let pixels = render(&device, &mut layer, &mut list);

        // Opaque black, as the GPU target is cleared.
        let mut cpu = [0u8, 0, 0, 255].repeat((W * H) as usize);
        let slots: Vec<Option<&ImmediateImage>> = images.iter().map(Some).collect();
        reference::rasterize(&list, &slots, &mut cpu, W, H, true);

        let mut seen = HashSet::new();
        for slot in 0..SLOTS {
            let want = slot_colour(slot);
            let got = pixel(&pixels, centre(slot));
            assert!(
                near(got, want, 2),
                "dirty={dirty_regions}: slot {slot} drew {got:?}, its image is {want:?}"
            );
            let reference = pixel(&cpu, centre(slot));
            assert!(
                near(reference, want, 2),
                "the CPU reference draws slot {slot} as {reference:?}, its image is {want:?}"
            );
            seen.insert(got);
        }
        assert_eq!(seen.len(), usize::from(SLOTS), "dirty={dirty_regions}: {seen:?}");
    }
}

#[test]
fn image_draws_keep_list_order_when_the_slot_changes() {
    let _serial = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let (red, green, blue) = ([230, 20, 20, 255], [20, 230, 20, 255], [20, 20, 230, 255]);
    for dirty_regions in [false, true] {
        let mut layer = Draw2dLayer::new();
        layer.set_dirty_regions(dirty_regions);
        layer.warm(&device, FORMAT);
        let mut list = Draw2dList::new();
        list.begin_frame();
        list.try_set_image(Draw2dImage(3), solid(red)).unwrap();
        list.try_set_image(Draw2dImage(12), solid(blue)).unwrap();
        // Stacked over one area, bottom to top: slot 3 (red), a green box, slot 12 (blue) over
        // the right half, then slot 3 again over the right quarter.
        let area = PxRect::new(16.0, 16.0, 128.0, 64.0);
        list.try_push_image(Draw2dImage(3), area, [0.0, 0.0, 1.0, 1.0], Color::WHITE)
            .unwrap();
        list.push_box(
            PxRect::new(16.0, 16.0, 128.0, 32.0),
            Color::rgb(0.007, 0.8, 0.007),
            0.0,
        );
        list.try_push_image(
            Draw2dImage(12),
            PxRect::new(80.0, 16.0, 64.0, 64.0),
            [0.0, 0.0, 1.0, 1.0],
            Color::WHITE,
        )
        .unwrap();
        list.try_push_image(
            Draw2dImage(3),
            PxRect::new(112.0, 16.0, 32.0, 64.0),
            [0.0, 0.0, 1.0, 1.0],
            Color::WHITE,
        )
        .unwrap();
        list.end_frame();
        let pixels = render(&device, &mut layer, &mut list);
        let at = |x, y| pixel(&pixels, (x, y));
        let label = format!("dirty={dirty_regions}");
        assert!(
            near(at(40, 64), red, 2),
            "{label}: slot 3 below everything: {:?}",
            at(40, 64)
        );
        assert!(
            near(at(40, 24), green, 8),
            "{label}: box over slot 3: {:?}",
            at(40, 24)
        );
        assert!(
            near(at(96, 24), blue, 2),
            "{label}: slot 12 over the box: {:?}",
            at(96, 24)
        );
        assert!(
            near(at(96, 64), blue, 2),
            "{label}: slot 12 over slot 3: {:?}",
            at(96, 64)
        );
        assert!(
            near(at(128, 24), red, 2),
            "{label}: slot 3 again on top: {:?}",
            at(128, 24)
        );
        assert!(
            near(at(128, 64), red, 2),
            "{label}: slot 3 again on top: {:?}",
            at(128, 64)
        );
        if !dirty_regions {
            // Three runs of one bound slot each: [slot 3, box], [slot 12], [slot 3].
            assert_eq!(layer.gpu_stats().draws, 3, "{:?}", layer.gpu_stats());
        }

        // A frame with no image instance is one draw.
        list.begin_frame();
        list.push_box(PxRect::new(0.0, 0.0, 8.0, 8.0), Color::WHITE, 0.0);
        list.end_frame();
        let _ = render(&device, &mut layer, &mut list);
        if !dirty_regions {
            assert_eq!(layer.gpu_stats().draws, 1, "{:?}", layer.gpu_stats());
        }
    }
}

#[test]
fn refilling_one_slot_leaves_the_other_slots() {
    let _serial = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let mut layer = Draw2dLayer::new();
    layer.warm(&device, FORMAT);
    let mut list = Draw2dList::new();
    sixteen_slots(&mut list);
    let _ = render(&device, &mut layer, &mut list);
    let textures = layer.gpu_stats().textures;

    // The next frame draws the same cells; only slot 5 gets a new image.
    let swapped = [250, 250, 250, 255];
    list.begin_frame();
    list.try_set_image(Draw2dImage(5), solid(swapped)).unwrap();
    for slot in 0..SLOTS {
        list.try_push_image(Draw2dImage(slot), cell(slot), [0.0, 0.0, 1.0, 1.0], Color::WHITE)
            .unwrap();
    }
    list.end_frame();
    let pixels = render(&device, &mut layer, &mut list);
    assert_eq!(
        layer.gpu_stats().textures,
        textures + 1,
        "one texture for the one new image"
    );
    for slot in 0..SLOTS {
        let want = if slot == 5 { swapped } else { slot_colour(slot) };
        let got = pixel(&pixels, centre(slot));
        assert!(near(got, want, 2), "slot {slot} drew {got:?}, want {want:?}");
    }
}
