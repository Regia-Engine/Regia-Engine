// SPDX-License-Identifier: MPL-2.0
//! Offscreen rendering of editor UI (no window): runs an egui pass, paints it with `egui-wgpu`
//! into a texture and reads the pixels back. Used by tests and evidence captures of panels such
//! as the Inspector; the editor binary's own present path is in `main.rs`.

use regia_render::RenderDevice;

/// Renders `run` as the whole UI of a `size` (pixels) window at `pixels_per_point` and returns the
/// pixels (sRGB, opaque dark background like the editor's clear colour).
///
/// The UI runs `passes` times before painting so grids and collapsing headers settle their sizes
/// (egui lays some widgets out from the previous pass); the last pass is painted.
///
/// # Errors
/// When the GPU readback fails.
pub fn render_ui_offscreen(
    device: &RenderDevice,
    size: [u32; 2],
    pixels_per_point: f32,
    passes: usize,
    mut run: impl FnMut(&mut egui::Ui),
) -> Result<egui::ColorImage, String> {
    let [width, height] = size;
    let ctx = egui::Context::default();
    ctx.set_visuals(egui::Visuals::dark());
    let input = || egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(width as f32 / pixels_per_point, height as f32 / pixels_per_point),
        )),
        ..Default::default()
    };
    ctx.set_pixels_per_point(pixels_per_point);
    let mut renderer = egui_wgpu::Renderer::new(
        &device.device,
        wgpu::TextureFormat::Rgba8UnormSrgb,
        Default::default(),
    );
    let mut output = ctx.run_ui(input(), &mut run);
    for _ in 1..passes.max(1) {
        // A capture waits for the previews and main-viewport warm queued by earlier passes so
        // the picture holds the rendered frame.
        crate::preview_worker::wait_idle();
        crate::play_warm::wait_idle();
        // Earlier passes' textures (the font atlas) must still be uploaded.
        for (id, deltas) in &output.textures_delta.set {
            for delta in deltas {
                renderer.update_texture(&device.device, &device.queue, *id, delta);
            }
        }
        output.textures_delta.set.clear();
        output.textures_delta.free.clear();
        output = ctx.run_ui(input(), &mut run);
    }
    for (id, deltas) in &output.textures_delta.set {
        for delta in deltas {
            renderer.update_texture(&device.device, &device.queue, *id, delta);
        }
    }
    let paint_jobs = ctx.tessellate(std::mem::take(&mut output.shapes), output.pixels_per_point);
    let screen = egui_wgpu::ScreenDescriptor {
        size_in_pixels: [width, height],
        pixels_per_point: output.pixels_per_point,
    };

    let texture = device.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("ui capture"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8UnormSrgb,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let rgba = paint_and_read(device, &mut renderer, &texture, &paint_jobs, &screen);
    for id in &output.textures_delta.free {
        renderer.free_texture(id);
    }
    output.textures_delta.clear();
    let rgba = rgba?;
    Ok(egui::ColorImage::from_rgba_unmultiplied(
        [width as usize, height as usize],
        &rgba,
    ))
}

/// Paints `jobs` over the editor's clear color into `texture` (its size is the screen's) and
/// returns its pixels: 8-bit RGBA, rows top to bottom without padding.
pub(crate) fn paint_and_read(
    device: &RenderDevice,
    renderer: &mut egui_wgpu::Renderer,
    texture: &wgpu::Texture,
    paint_jobs: &[egui::ClippedPrimitive],
    screen: &egui_wgpu::ScreenDescriptor,
) -> Result<Vec<u8>, String> {
    let [width, height] = screen.size_in_pixels;
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    let padded_row =
        (width * 4).div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT) * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let buffer = device.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("ui capture readback"),
        size: u64::from(padded_row) * u64::from(height),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = device
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("ui capture"),
        });
    renderer.update_buffers(&device.device, &device.queue, &mut encoder, paint_jobs, screen);
    {
        let mut pass = encoder
            .begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("ui capture pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: 0.02,
                            g: 0.02,
                            b: 0.025,
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: None,
                occlusion_query_set: None,
                timestamp_writes: None,
                multiview_mask: None,
            })
            .forget_lifetime();
        renderer.render(&mut pass, paint_jobs, screen);
    }
    encoder.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture,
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
        wgpu::Extent3d {
            width,
            height,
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
        .map_err(|e| format!("GPU poll failed: {e}"))?;
    rx.recv()
        .map_err(|_| "map callback dropped".to_string())?
        .map_err(|e| format!("readback failed: {e}"))?;
    let mapped = buffer
        .slice(..)
        .get_mapped_range()
        .map_err(|e| format!("map failed: {e:?}"))?;
    let row = (width * 4) as usize;
    let mut rgba = Vec::with_capacity(row * height as usize);
    for y in 0..height as usize {
        let start = y * padded_row as usize;
        rgba.extend_from_slice(&mapped[start..start + row]);
    }
    Ok(rgba)
}

/// Encodes an image as PNG bytes.
///
/// # Errors
/// When encoding fails.
pub fn png_bytes(image: &egui::ColorImage) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, image.width() as u32, image.height() as u32);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
        let bytes: Vec<u8> = image.pixels.iter().flat_map(|p| p.to_array()).collect();
        writer.write_image_data(&bytes).map_err(|e| e.to_string())?;
    }
    Ok(out)
}

/// Interactive offscreen `egui-wgpu` session for on-screen UI tests: feeds synthetic pointer and
/// keyboard events across frames on a persistent `egui::Context` and rasterizes frames through
/// `egui-wgpu` into an sRGB `ColorImage` for pixel verification.
pub struct InteractiveUiCapture<'a> {
    device: &'a RenderDevice,
    ctx: egui::Context,
    renderer: egui_wgpu::Renderer,
    size: [u32; 2],
    pixels_per_point: f32,
    time: f64,
}

impl<'a> InteractiveUiCapture<'a> {
    /// Creates an interactive offscreen `egui-wgpu` session with dark visuals and AccessKit enabled.
    #[must_use]
    pub fn new(device: &'a RenderDevice, size: [u32; 2], pixels_per_point: f32) -> Self {
        let ctx = egui::Context::default();
        ctx.set_visuals(egui::Visuals::dark());
        ctx.set_pixels_per_point(pixels_per_point);
        ctx.enable_accesskit();
        let renderer = egui_wgpu::Renderer::new(
            &device.device,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            Default::default(),
        );
        Self {
            device,
            ctx,
            renderer,
            size,
            pixels_per_point,
            time: 0.0,
        }
    }

    fn raw_input(&mut self, mut events: Vec<egui::Event>, modifiers: egui::Modifiers) -> egui::RawInput {
        self.time += 1.0 / 30.0;
        let [width, height] = self.size;
        // Held modifiers arrive as an event. `RawInput` no longer stores them.
        events.insert(0, egui::Event::ModifiersChanged(modifiers));
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(
                    width as f32 / self.pixels_per_point,
                    height as f32 / self.pixels_per_point,
                ),
            )),
            events,
            time: Some(self.time),
            ..Default::default()
        }
    }

    /// Runs one interactive egui pass without GPU readback, uploading any texture deltas.
    pub fn step(
        &mut self,
        events: Vec<egui::Event>,
        modifiers: egui::Modifiers,
        mut run: impl FnMut(&mut egui::Ui),
    ) -> egui::FullOutput {
        let raw = self.raw_input(events, modifiers);
        let mut output = self.ctx.run_ui(raw, &mut run);
        for (id, deltas) in &output.textures_delta.set {
            for delta in deltas {
                self.renderer
                    .update_texture(&self.device.device, &self.device.queue, *id, delta);
            }
        }
        for id in &output.textures_delta.free {
            self.renderer.free_texture(id);
        }
        output.textures_delta.clear();
        output
    }

    /// Runs one interactive egui pass, renders it with `egui-wgpu` into an offscreen texture, and
    /// reads back the sRGB RGBA pixels together with the `FullOutput` (including AccessKit updates).
    ///
    /// # Errors
    /// When GPU readback fails.
    pub fn render_frame(
        &mut self,
        events: Vec<egui::Event>,
        modifiers: egui::Modifiers,
        mut run: impl FnMut(&mut egui::Ui),
    ) -> Result<(egui::ColorImage, egui::FullOutput), String> {
        let raw = self.raw_input(events, modifiers);
        let mut output = self.ctx.run_ui(raw, &mut run);
        for (id, deltas) in &output.textures_delta.set {
            for delta in deltas {
                self.renderer
                    .update_texture(&self.device.device, &self.device.queue, *id, delta);
            }
        }
        let paint_jobs = self
            .ctx
            .tessellate(std::mem::take(&mut output.shapes), output.pixels_per_point);
        let [width, height] = self.size;
        let screen = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [width, height],
            pixels_per_point: output.pixels_per_point,
        };
        let texture = self.device.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("interactive ui capture"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let padded_row =
            (width * 4).div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT) * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let buffer = self.device.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("interactive ui capture readback"),
            size: u64::from(padded_row) * u64::from(height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = self
            .device
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("interactive ui capture"),
            });
        self.renderer.update_buffers(
            &self.device.device,
            &self.device.queue,
            &mut encoder,
            &paint_jobs,
            &screen,
        );
        {
            let mut pass = encoder
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("interactive ui capture pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color {
                                r: 0.02,
                                g: 0.02,
                                b: 0.025,
                                a: 1.0,
                            }),
                            store: wgpu::StoreOp::Store,
                        },
                        depth_slice: None,
                    })],
                    depth_stencil_attachment: None,
                    occlusion_query_set: None,
                    timestamp_writes: None,
                    multiview_mask: None,
                })
                .forget_lifetime();
            self.renderer.render(&mut pass, &paint_jobs, &screen);
        }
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
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        self.device.queue.submit([encoder.finish()]);
        for id in &output.textures_delta.free {
            self.renderer.free_texture(id);
        }
        output.textures_delta.clear();

        let (tx, rx) = std::sync::mpsc::channel();
        buffer.slice(..).map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        self.device
            .device
            .poll(wgpu::PollType::wait_indefinitely())
            .map_err(|e| format!("GPU poll failed: {e}"))?;
        rx.recv()
            .map_err(|_| "map callback dropped".to_string())?
            .map_err(|e| format!("readback failed: {e}"))?;
        let mapped = buffer
            .slice(..)
            .get_mapped_range()
            .map_err(|e| format!("map failed: {e:?}"))?;
        let row = (width * 4) as usize;
        let mut rgba = Vec::with_capacity(row * height as usize);
        for y in 0..height as usize {
            let start = y * padded_row as usize;
            rgba.extend_from_slice(&mapped[start..start + row]);
        }
        let image = egui::ColorImage::from_rgba_unmultiplied([width as usize, height as usize], &rgba);
        Ok((image, output))
    }
}
