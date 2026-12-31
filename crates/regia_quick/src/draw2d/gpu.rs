// SPDX-License-Identifier: MPL-2.0
//
// Adapted (P-05, docs/ported-sources.toml), each change for a named issue:
// - no intermediate UI target and composite pass: the list draws straight into the frame, so
//   `warm()` leaves nothing for the first frame to create and a resize allocates nothing;
//   blending happens in the target's space and the sRGB encode for unorm targets moved into the
//   draw shader;
// - the instance buffer starts at 256 KiB and only grows; the glyph atlas is `regia_ui`'s paged
//   atlas (texture arrays) instead of one 2048² page that started over when full;
// - glyphs come from `regia_ui`'s `TextSystem` (no font, font name or metric table enters);
// - the fixed brand-image slots became `IMAGE_SLOTS` caller-filled slots, each its own bind group
//   (group 1), with one instanced draw per run of instances that sample one slot;
// - per-format pipelines, creation counters and the bytes-uploaded count for agents.

//! The GPU side of the 2D draw list: one instanced pipeline per target format, the glyph atlas
//! pages as texture arrays, the image slots and a grow-only instance buffer.
//!
//! Each image slot is one texture bound as its own bind group (group 1), so a frame binds one
//! slot at a time: the instances are drawn as runs that break where an image instance samples a
//! different slot than the bound one (`image_runs`). Instances of other kinds draw under any
//! bound slot, so a list that draws one image, or images of one slot, is still one draw.

use regia_render::{ImmediateImage, ImmediateImageFormat, RenderDevice};
use regia_ui::atlas::PAGE_SIZE;

use super::tiles::{Draw2dTileStats, Draw2dTiles};
use super::{
    ATLAS_PAGES, Draw2dBlendSpace, Draw2dFrame, Draw2dImage, Draw2dInstance, Draw2dList, IMAGE_SLOTS, SHADER,
    kind,
};

/// Initial instance buffer size (3276 instances).
const INITIAL_INSTANCE_BYTES: u64 = 1 << 18;

/// The layer's GPU counters (for agents and the creation checks).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Draw2dGpuStats {
    /// Frames the layer drew.
    pub frames: u64,
    /// Render pipelines created so far (one per target format).
    pub pipelines: u32,
    /// Buffers created so far (the uniform buffer and every instance buffer).
    pub buffers: u32,
    /// Textures created so far (atlas arrays and images).
    pub textures: u32,
    /// Bytes written to the GPU by the last frame (instances, atlas pages, images, uniform).
    pub bytes_uploaded: u64,
    /// Instance buffer capacity in bytes.
    pub instance_capacity: u64,
    /// Instances in the last frame.
    pub instances: u32,
    /// Instanced draws the last frame recorded: one per run of instances that sample one image
    /// slot (with dirty regions on, one per such run in each dirty run of tiles).
    pub draws: u32,
    /// Dirty-region counters of the last frame (all zero with dirty regions off).
    pub tiles: Draw2dTileStats,
    /// The last frame asked for [`Draw2dBlendSpace::DisplaySrgb`] on an sRGB or float target
    /// that could not be copied (no target texture, no `COPY_SRC`, or a size or format that does
    /// not match the view), so its overlay blended with the frame in linear light.
    pub display_fallback: bool,
}

#[repr(C)]
#[derive(Clone, Copy, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
struct Uniform {
    size: [f32; 2],
    /// 1: encode to sRGB in the shader (8-bit unorm targets).
    encode: f32,
    /// 1: [`Draw2dBlendSpace::DisplaySrgb`] (images and color glyphs hold display values).
    display: f32,
}

/// The draw list's GPU state. Lives with the overlay (render thread) or in a shell's renderer.
#[derive(Default)]
pub struct Draw2dLayer {
    gpu: Option<Gpu>,
    stats: Draw2dGpuStats,
    /// The frame staged by [`Draw2dLayer::draw_list`] (a shell's direct path).
    frame: Draw2dFrame,
    /// Dirty regions on: the list draws into a retained UI target, tile by tile.
    dirty_regions: bool,
    tiles: Draw2dTiles,
    /// The instances of the dirty tiles (reused).
    scratch: Vec<Draw2dInstance>,
    /// Where the layer blends.
    blend_space: Draw2dBlendSpace,
    /// A display-space fallback was already logged.
    fallback_logged: bool,
    /// The draw runs of the instances the frame draws (reused).
    runs: Vec<ImageRun>,
}

/// A run of consecutive instances drawn with one image slot bound: instances `start..end`, and
/// the slot (`None`: no image instance in the frame, `Some(slot)` past the last slot: transparent).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ImageRun {
    start: u32,
    end: u32,
    slot: Option<u8>,
}

/// The image slot an image instance samples.
fn image_slot(instance: &Draw2dInstance) -> Option<u8> {
    // Slots are 0..IMAGE_SLOTS (at most 255), stored as an exact small float.
    (instance.params[0] == kind::IMAGE).then(|| instance.params[3].clamp(0.0, 255.0) as u8)
}

/// Splits `instances` into the fewest runs that keep their order and bind one image slot each:
/// a run ends only before an image instance of a different slot than the run's. Writes the runs
/// into `runs` (cleared first; its capacity is reused).
fn image_runs(instances: &[Draw2dInstance], runs: &mut Vec<ImageRun>) {
    runs.clear();
    let Ok(len) = u32::try_from(instances.len()) else {
        return;
    };
    if len == 0 {
        return;
    }
    let mut run = ImageRun {
        start: 0,
        end: len,
        slot: instances.iter().find_map(image_slot),
    };
    for (i, instance) in (0u32..).zip(instances) {
        let Some(slot) = image_slot(instance) else {
            continue;
        };
        if run.slot != Some(slot) {
            runs.push(ImageRun { end: i, ..run });
            run = ImageRun {
                start: i,
                end: len,
                slot: Some(slot),
            };
        }
    }
    runs.push(run);
}

struct Gpu {
    pipelines: Vec<(wgpu::TextureFormat, wgpu::RenderPipeline)>,
    shader: wgpu::ShaderModule,
    layout: wgpu::PipelineLayout,
    bgl: wgpu::BindGroupLayout,
    bind: wgpu::BindGroup,
    /// Layout of one image slot (group 1: the slot's texture).
    image_bgl: wgpu::BindGroupLayout,
    /// One bind group per slot; an unfilled slot binds the blank 1 × 1 texture.
    images: [wgpu::BindGroup; IMAGE_SLOTS],
    /// The blank 1 × 1 texture as a slot (bound when no image instance is drawn, or for a slot
    /// past the last). The bind groups keep the texture alive.
    blank_image: wgpu::BindGroup,
    sampler: wgpu::Sampler,
    mono: wgpu::Texture,
    mono_view: wgpu::TextureView,
    color: wgpu::Texture,
    color_view: wgpu::TextureView,
    color_layers: u32,
    buffer: wgpu::Buffer,
    capacity: u64,
    uniform: wgpu::Buffer,
    last_uniform: Option<Uniform>,
    /// Dirty regions: the composite's layout, the clear pipeline (at most one), the composite
    /// pipelines per frame format and the retained target.
    composite_bgl: wgpu::BindGroupLayout,
    composite_layout: wgpu::PipelineLayout,
    clear_layout: wgpu::PipelineLayout,
    clears: Vec<(wgpu::TextureFormat, wgpu::RenderPipeline)>,
    composites: Vec<(wgpu::TextureFormat, &'static str, wgpu::RenderPipeline)>,
    retained: Option<Retained>,
    /// Display-space composite: the layout reading the UI target and the copied frame, and the
    /// copy of the frame under the painted tiles.
    display_bgl: wgpu::BindGroupLayout,
    display_layout: wgpu::PipelineLayout,
    backdrop: Option<Backdrop>,
}

impl Draw2dLayer {
    /// A layer with no GPU state yet ([`Self::warm`] builds it).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Builds the pipeline for `format`, the atlas textures, the image slots, the uniform and the
    /// instance buffer, so the first frame that draws creates nothing. With dirty regions on it
    /// also builds the retained path's pipelines; the retained target itself is created by the
    /// first frame (it takes the frame's size) and again on a resize.
    pub fn warm(&mut self, device: &RenderDevice, format: wgpu::TextureFormat) {
        let _span = tracing::info_span!(target: "regia_quick", "draw2d_warm").entered();
        let retained = self.retained_for(format);
        let space = self.blend_space;
        let stats = &mut self.stats;
        let gpu = self.gpu.get_or_insert_with(|| Gpu::new(device, stats));
        gpu.pipeline(device, format, stats);
        if retained {
            let ui = ui_format(space);
            gpu.pipeline(device, ui, stats);
            gpu.clear_pipeline(device, ui, stats);
            gpu.composite_pipeline(device, format, composite_entry(space, format, true), stats);
        }
    }

    /// Blends in `space` from the next frame on ([`Draw2dBlendSpace::Linear`] by default). A
    /// change redraws every tile.
    pub fn set_blend_space(&mut self, space: Draw2dBlendSpace) {
        if space != self.blend_space {
            self.blend_space = space;
            self.tiles.invalidate();
        }
    }

    /// Where the layer blends.
    #[must_use]
    pub fn blend_space(&self) -> Draw2dBlendSpace {
        self.blend_space
    }

    /// Whether a frame of `format` goes through the retained UI target: with dirty regions on,
    /// and in display space on a target the hardware blends in linear light.
    fn retained_for(&self, format: wgpu::TextureFormat) -> bool {
        self.dirty_regions || (self.blend_space == Draw2dBlendSpace::DisplaySrgb && !encodes(format))
    }

    /// Turns dirty regions on or off (off by default). On, the layer keeps a retained UI target
    /// the size of the frame, hashes the list per tile ([`Draw2dTiles`]) and redraws only the
    /// tiles whose instances changed, then composites the UI target over the frame.
    pub fn set_dirty_regions(&mut self, on: bool) {
        if on != self.dirty_regions {
            self.dirty_regions = on;
            self.tiles.invalidate();
        }
    }

    /// Uses `tile_w` × `tile_h` pixel tiles for dirty regions (default 256 × 64).
    pub fn set_tile_size(&mut self, tile_w: u32, tile_h: u32) {
        self.tiles = Draw2dTiles::new(tile_w, tile_h);
    }

    /// Whether dirty regions are on.
    #[must_use]
    pub fn dirty_regions(&self) -> bool {
        self.dirty_regions
    }

    /// The layer's counters.
    #[must_use]
    pub fn gpu_stats(&self) -> Draw2dGpuStats {
        self.stats
    }

    /// Draws `list` over `view` (`width` × `height` pixels of `format`): hands the list over to
    /// the layer's staged frame, uploads what changed and records one instanced draw per run of
    /// instances that sample one image slot.
    #[allow(clippy::too_many_arguments)] // the overlay's target description plus the list
    pub fn draw_list(
        &mut self,
        device: &RenderDevice,
        encoder: &mut wgpu::CommandEncoder,
        view: &wgpu::TextureView,
        format: wgpu::TextureFormat,
        width: u32,
        height: u32,
        list: &mut Draw2dList,
    ) {
        let mut frame = std::mem::take(&mut self.frame);
        list.hand_over(&mut frame);
        self.draw_frame(device, encoder, view, format, width, height, &mut frame);
        self.frame = frame;
    }

    /// Draws a staged frame ([`Draw2dList::hand_over`]): uploads its atlas pages and images
    /// (then forgets them) and its instances, and records one instanced draw per run of instances
    /// that sample one image slot. [`Draw2dBlendSpace::DisplaySrgb`] on an sRGB or float target
    /// needs the target texture ([`Self::draw_frame_with_target`]); without it that frame blends
    /// in linear light.
    #[allow(clippy::too_many_arguments)] // the overlay's target description plus the frame
    pub fn draw_frame(
        &mut self,
        device: &RenderDevice,
        encoder: &mut wgpu::CommandEncoder,
        view: &wgpu::TextureView,
        format: wgpu::TextureFormat,
        width: u32,
        height: u32,
        frame: &mut Draw2dFrame,
    ) {
        self.draw_frame_with_target(device, encoder, view, None, format, width, height, frame);
    }

    /// [`Self::draw_frame`] with the texture behind `view`. Only
    /// [`Draw2dBlendSpace::DisplaySrgb`] on an sRGB or float target reads it: the frame under the
    /// painted tiles is copied (the texture needs `COPY_SRC`) so the overlay can blend with its
    /// display values.
    #[allow(clippy::too_many_arguments)] // the overlay's target description plus the frame
    pub fn draw_frame_with_target(
        &mut self,
        device: &RenderDevice,
        encoder: &mut wgpu::CommandEncoder,
        view: &wgpu::TextureView,
        target: Option<&wgpu::Texture>,
        format: wgpu::TextureFormat,
        width: u32,
        height: u32,
        frame: &mut Draw2dFrame,
    ) {
        if width == 0 || height == 0 {
            return;
        }
        let _span = tracing::info_span!(target: "regia_quick", "draw2d_draw").entered();
        self.stats.display_fallback = false;
        if self.retained_for(format) {
            self.draw_retained(device, encoder, view, target, format, width, height, frame);
            return;
        }
        let display = self.blend_space == Draw2dBlendSpace::DisplaySrgb;
        let Self { gpu, stats, runs, .. } = self;
        stats.tiles = Draw2dTileStats::default();
        stats.draws = 0;
        let gpu = gpu.get_or_insert_with(|| Gpu::new(device, stats));
        let mut uploaded = 0u64;
        uploaded += gpu.upload_pages(device, frame, stats);
        uploaded += gpu.upload_images(device, frame, stats);
        frame.invalidate = false;
        uploaded += gpu.upload_uniform(device, format, width, height, display);
        uploaded += gpu.upload_instances(device, &frame.instances, stats);
        stats.frames += 1;
        stats.bytes_uploaded = uploaded;
        stats.instance_capacity = gpu.capacity;
        stats.instances = u32::try_from(frame.instances.len()).unwrap_or(u32::MAX);
        if frame.instances.is_empty() {
            return;
        }
        let pipeline_index = gpu.pipeline(device, format, stats);
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("regia draw2d"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Load,
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
        pass.set_pipeline(&gpu.pipelines[pipeline_index].1);
        pass.set_bind_group(0, &gpu.bind, &[]);
        image_runs(&frame.instances, runs);
        stats.draws = gpu.draw_runs(&mut pass, runs);
    }

    /// The dirty-region path: hash the list per tile, redraw the dirty runs of the retained UI
    /// target (scissored: clear, then the instances that touch a dirty tile), and composite the
    /// UI target over `view`. A frame with no dirty tile writes nothing to the GPU, except in
    /// display space on an sRGB or float target, where the frame under the painted tiles is
    /// copied every frame (the world under the HUD changes).
    #[allow(clippy::too_many_arguments)] // the overlay's target description plus the frame
    fn draw_retained(
        &mut self,
        device: &RenderDevice,
        encoder: &mut wgpu::CommandEncoder,
        view: &wgpu::TextureView,
        target: Option<&wgpu::Texture>,
        format: wgpu::TextureFormat,
        width: u32,
        height: u32,
        frame: &mut Draw2dFrame,
    ) {
        let Self {
            gpu,
            stats,
            tiles,
            scratch,
            blend_space,
            fallback_logged,
            runs,
            ..
        } = self;
        let space = *blend_space;
        let display = space == Draw2dBlendSpace::DisplaySrgb;
        let ui = ui_format(space);
        let gpu = gpu.get_or_insert_with(|| Gpu::new(device, stats));
        let mut uploaded = 0u64;
        uploaded += gpu.upload_pages(device, frame, stats);
        let images = gpu.upload_images(device, frame, stats);
        uploaded += images;
        if std::mem::take(&mut frame.invalidate) || images > 0 {
            tiles.invalidate();
        }
        if gpu.ensure_retained(device, ui, width, height, stats) {
            tiles.invalidate();
        }
        uploaded += gpu.upload_uniform(device, ui, width, height, display);
        let dirty_runs = tiles.update(&frame.instances, width, height).len();
        let tile_stats = tiles.stats();
        scratch.clear();
        if dirty_runs > 0 {
            scratch.extend(
                frame
                    .instances
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| tiles.instance_is_dirty(*i))
                    .map(|(_, inst)| *inst),
            );
        }
        uploaded += gpu.upload_instances(device, scratch, stats);
        stats.frames += 1;
        stats.bytes_uploaded = uploaded;
        stats.instance_capacity = gpu.capacity;
        stats.instances = u32::try_from(frame.instances.len()).unwrap_or(u32::MAX);
        stats.tiles = tile_stats;
        stats.draws = 0;
        if dirty_runs > 0 {
            let full = tile_stats.dirty_tiles == tile_stats.tiles;
            let draw = gpu.pipeline(device, ui, stats);
            let clear = gpu.clear_pipeline(device, ui, stats);
            let Some(retained) = gpu.retained.as_ref() else {
                return;
            };
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("regia draw2d dirty tiles"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &retained.view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: if full {
                            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
                        } else {
                            wgpu::LoadOp::Load
                        },
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            image_runs(scratch, runs);
            for &run in tiles.runs() {
                let [x, y, w, h] = tiles.run_rect(run);
                if w == 0 || h == 0 {
                    continue;
                }
                pass.set_scissor_rect(x, y, w, h);
                if !full {
                    pass.set_pipeline(&gpu.clears[clear].1);
                    pass.draw(0..3, 0..1);
                }
                if !runs.is_empty() {
                    pass.set_pipeline(&gpu.pipelines[draw].1);
                    pass.set_bind_group(0, &gpu.bind, &[]);
                    stats.draws += gpu.draw_runs(&mut pass, runs);
                }
            }
        }
        if tile_stats.painted_tiles == 0 {
            // The retained target is empty (every tile that held paint was cleared).
            return;
        }
        // Display space on a target the hardware blends in linear light: copy the frame under the
        // painted tiles and blend in the shader, or fall back to the linear blend.
        let backdrop = display
            && !encodes(format)
            && {
                let copied =
                    target.is_some_and(|t| gpu.ensure_backdrop(device, t, format, width, height, stats));
                if !copied {
                    stats.display_fallback = true;
                    if !*fallback_logged {
                        *fallback_logged = true;
                        tracing::warn!(
                            target: "regia_quick",
                            "draw2d display-space blending needs a copyable {format:?} target texture; blending in linear light"
                        );
                    }
                }
                copied
            };
        if backdrop && let (Some(target), Some(copy)) = (target, gpu.backdrop.as_ref()) {
            for &run in tiles.painted_runs() {
                let [x, y, w, h] = tiles.run_rect(run);
                if w == 0 || h == 0 {
                    continue;
                }
                let origin = wgpu::Origin3d { x, y, z: 0 };
                encoder.copy_texture_to_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: target,
                        mip_level: 0,
                        origin,
                        aspect: wgpu::TextureAspect::All,
                    },
                    wgpu::TexelCopyTextureInfo {
                        texture: &copy.texture,
                        mip_level: 0,
                        origin,
                        aspect: wgpu::TextureAspect::All,
                    },
                    wgpu::Extent3d {
                        width: w,
                        height: h,
                        depth_or_array_layers: 1,
                    },
                );
            }
        }
        let entry = composite_entry(space, format, backdrop);
        let composite = gpu.composite_pipeline(device, format, entry, stats);
        let bind = if backdrop {
            gpu.backdrop.as_ref().map(|b| &b.bind)
        } else {
            gpu.retained.as_ref().map(|r| &r.bind)
        };
        let Some(bind) = bind else {
            return;
        };
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("regia draw2d composite"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Load,
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
        pass.set_pipeline(&gpu.composites[composite].2);
        pass.set_bind_group(0, bind, &[]);
        // Only the painted tiles hold anything: one scissored triangle per run of them, so the
        // composite reads and blends the HUD's area, not the whole frame.
        for &run in tiles.painted_runs() {
            let [x, y, w, h] = tiles.run_rect(run);
            if w == 0 || h == 0 {
                continue;
            }
            pass.set_scissor_rect(x, y, w, h);
            pass.draw(0..3, 0..1);
        }
    }
}

/// Format of the retained UI target: premultiplied colour, blended in linear and stored
/// sRGB-encoded (the precision of the direct path on an sRGB frame).
pub const UI_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;

/// Format of the retained UI target in [`Draw2dBlendSpace::DisplaySrgb`]: display values
/// premultiplied in display space, blended as stored.
pub const UI_DISPLAY_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

/// The retained UI target's format for `space`.
fn ui_format(space: Draw2dBlendSpace) -> wgpu::TextureFormat {
    match space {
        Draw2dBlendSpace::Linear => UI_FORMAT,
        Draw2dBlendSpace::DisplaySrgb => UI_DISPLAY_FORMAT,
    }
}

/// 8-bit unorm targets store sRGB-encoded colour without hardware conversion, so the hardware
/// blends their display values.
fn encodes(format: wgpu::TextureFormat) -> bool {
    matches!(
        format,
        wgpu::TextureFormat::Rgba8Unorm | wgpu::TextureFormat::Bgra8Unorm
    )
}

/// The composite fragment entry for a frame of `format` in `space` (`backdrop`: the frame under
/// the painted tiles was copied).
fn composite_entry(space: Draw2dBlendSpace, format: wgpu::TextureFormat, backdrop: bool) -> &'static str {
    match (space, encodes(format)) {
        (Draw2dBlendSpace::Linear, true) => "fs_composite_encode",
        (Draw2dBlendSpace::Linear, false) | (Draw2dBlendSpace::DisplaySrgb, true) => "fs_composite",
        (Draw2dBlendSpace::DisplaySrgb, false) if backdrop => "fs_composite_display",
        (Draw2dBlendSpace::DisplaySrgb, false) => "fs_composite_decode",
    }
}

/// The retained UI target of the dirty-region path.
struct Retained {
    _texture: wgpu::Texture,
    view: wgpu::TextureView,
    bind: wgpu::BindGroup,
    format: wgpu::TextureFormat,
    width: u32,
    height: u32,
}

/// The copy of the frame under the painted tiles ([`Draw2dBlendSpace::DisplaySrgb`] on an sRGB
/// or float target), bound with the retained UI target.
struct Backdrop {
    texture: wgpu::Texture,
    bind: wgpu::BindGroup,
    /// Format of the copied texture and of the view the composite reads.
    texture_format: wgpu::TextureFormat,
    view_format: wgpu::TextureFormat,
    width: u32,
    height: u32,
}

fn instance_buffer(device: &RenderDevice, size: u64) -> wgpu::Buffer {
    device.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("regia draw2d instances"),
        size,
        usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

fn page_array(device: &RenderDevice, format: wgpu::TextureFormat, layers: u32) -> wgpu::Texture {
    device.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("regia draw2d glyph pages"),
        size: wgpu::Extent3d {
            width: PAGE_SIZE,
            height: PAGE_SIZE,
            depth_or_array_layers: layers,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        // Copied from when a grown array replaces it.
        usage: wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_DST
            | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    })
}

fn array_view(texture: &wgpu::Texture) -> wgpu::TextureView {
    texture.create_view(&wgpu::TextureViewDescriptor {
        dimension: Some(wgpu::TextureViewDimension::D2Array),
        ..Default::default()
    })
}

/// Uploads an image as premultiplied sRGB RGBA8 (an R8 image becomes a white mask).
fn upload_image(device: &RenderDevice, image: &ImmediateImage) -> (wgpu::TextureView, u64) {
    let (w, h) = (image.width.max(1), image.height.max(1));
    let texels = (w as usize) * (h as usize);
    let mut rgba: Vec<u8> = match image.format {
        ImmediateImageFormat::R8 => image
            .data
            .iter()
            .take(texels)
            .flat_map(|&a| [a, a, a, a])
            .collect(),
        ImmediateImageFormat::Rgba8SrgbPremultiplied => image.data.iter().take(texels * 4).copied().collect(),
    };
    rgba.resize(texels * 4, 0);
    let texture = device.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("regia draw2d image"),
        size: wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8UnormSrgb,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    device.queue.write_texture(
        texture.as_image_copy(),
        &rgba,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(w * 4),
            rows_per_image: Some(h),
        },
        wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        },
    );
    (
        texture.create_view(&wgpu::TextureViewDescriptor::default()),
        rgba.len() as u64,
    )
}

impl Gpu {
    fn new(device: &RenderDevice, stats: &mut Draw2dGpuStats) -> Self {
        let dev = &device.device;
        let mono = page_array(device, wgpu::TextureFormat::R8Unorm, ATLAS_PAGES);
        // Colour (emoji) pages are rare: one layer until a second page appears.
        let color = page_array(device, wgpu::TextureFormat::Rgba8UnormSrgb, 1);
        let (blank, _) = upload_image(
            device,
            &ImmediateImage {
                width: 1,
                height: 1,
                format: ImmediateImageFormat::Rgba8SrgbPremultiplied,
                data: std::sync::Arc::from(vec![0u8; 4]),
            },
        );
        stats.textures += 3;
        let sampler = dev.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("regia draw2d sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });
        let uniform = dev.create_buffer(&wgpu::BufferDescriptor {
            label: Some("regia draw2d uniform"),
            size: std::mem::size_of::<Uniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let buffer = instance_buffer(device, INITIAL_INSTANCE_BYTES);
        stats.buffers += 2;
        let texture_entry =
            |binding: u32, dimension: wgpu::TextureViewDimension| wgpu::BindGroupLayoutEntry {
                binding,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: true },
                    view_dimension: dimension,
                    multisampled: false,
                },
                count: None,
            };
        let entries = [
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 1,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                count: None,
            },
            texture_entry(2, wgpu::TextureViewDimension::D2Array),
            texture_entry(3, wgpu::TextureViewDimension::D2Array),
        ];
        let bgl = dev.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("regia draw2d bgl"),
            entries: &entries,
        });
        let image_bgl = dev.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("regia draw2d image bgl"),
            entries: &[texture_entry(0, wgpu::TextureViewDimension::D2)],
        });
        let layout = dev.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("regia draw2d pl"),
            bind_group_layouts: &[Some(&bgl), Some(&image_bgl)],
            immediate_size: 0,
        });
        let shader = dev.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("regia draw2d"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let composite_bgl = dev.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("regia draw2d composite bgl"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 8,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: false },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            }],
        });
        let composite_layout = dev.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("regia draw2d composite pl"),
            bind_group_layouts: &[Some(&composite_bgl)],
            immediate_size: 0,
        });
        let unfiltered = |binding: u32| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: false },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let display_bgl = dev.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("regia draw2d display composite bgl"),
            entries: &[unfiltered(8), unfiltered(9)],
        });
        let display_layout = dev.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("regia draw2d display composite pl"),
            bind_group_layouts: &[Some(&display_bgl)],
            immediate_size: 0,
        });
        let clear_layout = dev.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("regia draw2d clear pl"),
            bind_group_layouts: &[],
            immediate_size: 0,
        });
        let mono_view = array_view(&mono);
        let color_view = array_view(&color);
        let bind = bind_group(device, &bgl, &uniform, &sampler, &mono_view, &color_view);
        let images = std::array::from_fn(|_| image_bind_group(device, &image_bgl, &blank));
        let blank_image = image_bind_group(device, &image_bgl, &blank);
        Self {
            pipelines: Vec::new(),
            shader,
            layout,
            bgl,
            bind,
            image_bgl,
            images,
            blank_image,
            sampler,
            mono,
            mono_view,
            color,
            color_view,
            color_layers: 1,
            buffer,
            capacity: INITIAL_INSTANCE_BYTES,
            uniform,
            last_uniform: None,
            composite_bgl,
            composite_layout,
            clear_layout,
            clears: Vec::new(),
            composites: Vec::new(),
            retained: None,
            display_bgl,
            display_layout,
            backdrop: None,
        }
    }

    /// Writes the uniform when the target size or encoding changed; returns the bytes written.
    fn upload_uniform(
        &mut self,
        device: &RenderDevice,
        format: wgpu::TextureFormat,
        width: u32,
        height: u32,
        display: bool,
    ) -> u64 {
        // 8-bit unorm targets store sRGB-encoded colour; sRGB views encode in hardware and
        // float targets hold linear values. Display space only ever draws to 8-bit unorm
        // targets (the frame itself or the display UI target).
        let encode = encodes(format);
        let uniform = Uniform {
            size: [width as f32, height as f32],
            encode: if encode { 1.0 } else { 0.0 },
            display: if display { 1.0 } else { 0.0 },
        };
        if self.last_uniform == Some(uniform) {
            return 0;
        }
        device
            .queue
            .write_buffer(&self.uniform, 0, bytemuck::bytes_of(&uniform));
        self.last_uniform = Some(uniform);
        std::mem::size_of::<Uniform>() as u64
    }

    /// Writes `instances` at the start of the instance buffer (growing it first if needed);
    /// returns the bytes written.
    fn upload_instances(
        &mut self,
        device: &RenderDevice,
        instances: &[super::Draw2dInstance],
        stats: &mut Draw2dGpuStats,
    ) -> u64 {
        let bytes: &[u8] = bytemuck::cast_slice(instances);
        let len = bytes.len() as u64;
        if len > self.capacity {
            self.capacity = len.next_power_of_two();
            self.buffer = instance_buffer(device, self.capacity);
            stats.buffers += 1;
        }
        if len > 0 {
            device.queue.write_buffer(&self.buffer, 0, bytes);
        }
        len
    }

    /// Creates (or recreates on a resize or a format change) the retained UI target; true when
    /// it did.
    fn ensure_retained(
        &mut self,
        device: &RenderDevice,
        format: wgpu::TextureFormat,
        width: u32,
        height: u32,
        stats: &mut Draw2dGpuStats,
    ) -> bool {
        if self
            .retained
            .as_ref()
            .is_some_and(|r| r.format == format && r.width == width && r.height == height)
        {
            return false;
        }
        // The backdrop's bind group holds the old UI target's view.
        self.backdrop = None;
        let texture = device.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("regia draw2d retained ui"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let bind = device.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("regia draw2d composite bg"),
            layout: &self.composite_bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 8,
                resource: wgpu::BindingResource::TextureView(&view),
            }],
        });
        stats.textures += 1;
        tracing::debug!(target: "regia_quick", "draw2d retained target {width}x{height}");
        self.retained = Some(Retained {
            _texture: texture,
            view,
            bind,
            format,
            width,
            height,
        });
        true
    }

    /// Makes the backdrop copy of `target` (viewed as `format`, `width` x `height`) ready; false
    /// when `target` cannot be copied or does not match the view.
    fn ensure_backdrop(
        &mut self,
        device: &RenderDevice,
        target: &wgpu::Texture,
        format: wgpu::TextureFormat,
        width: u32,
        height: u32,
        stats: &mut Draw2dGpuStats,
    ) -> bool {
        let texture_format = target.format();
        let usable = target.usage().contains(wgpu::TextureUsages::COPY_SRC)
            && target.width() >= width
            && target.height() >= height
            && target.sample_count() == 1
            && (texture_format == format
                || texture_format.remove_srgb_suffix() == format.remove_srgb_suffix());
        if !usable {
            return false;
        }
        if self.backdrop.as_ref().is_some_and(|b| {
            b.texture_format == texture_format
                && b.view_format == format
                && b.width == width
                && b.height == height
        }) {
            return true;
        }
        let Some(retained) = self.retained.as_ref() else {
            return false;
        };
        let view_formats = [format];
        let texture = device.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("regia draw2d display backdrop"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: texture_format,
            usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: if texture_format == format {
                &[]
            } else {
                &view_formats
            },
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor {
            format: Some(format),
            ..Default::default()
        });
        let bind = device.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("regia draw2d display composite bg"),
            layout: &self.display_bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 8,
                    resource: wgpu::BindingResource::TextureView(&retained.view),
                },
                wgpu::BindGroupEntry {
                    binding: 9,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
            ],
        });
        stats.textures += 1;
        tracing::debug!(target: "regia_quick", "draw2d display backdrop {width}x{height} {format:?}");
        self.backdrop = Some(Backdrop {
            texture,
            bind,
            texture_format,
            view_format: format,
            width,
            height,
        });
        true
    }

    /// The index of `format`'s clear pipeline in `self.clears` (built on first use).
    fn clear_pipeline(
        &mut self,
        device: &RenderDevice,
        format: wgpu::TextureFormat,
        stats: &mut Draw2dGpuStats,
    ) -> usize {
        if let Some(i) = self.clears.iter().position(|(f, _)| *f == format) {
            return i;
        }
        let pipeline = self.full_screen_pipeline(device, &self.clear_layout, "fs_clear", format, None);
        stats.pipelines += 1;
        self.clears.push((format, pipeline));
        self.clears.len() - 1
    }

    /// The index of the composite pipeline for `format` and fragment `entry` in
    /// `self.composites` (built on first use). `fs_composite_display` blends in the shader
    /// (no hardware blend); every other entry blends premultiplied over.
    fn composite_pipeline(
        &mut self,
        device: &RenderDevice,
        format: wgpu::TextureFormat,
        entry: &'static str,
        stats: &mut Draw2dGpuStats,
    ) -> usize {
        if let Some(i) = self
            .composites
            .iter()
            .position(|(f, e, _)| *f == format && *e == entry)
        {
            return i;
        }
        let pipeline = if entry == "fs_composite_display" {
            self.full_screen_pipeline(device, &self.display_layout, entry, format, None)
        } else {
            self.full_screen_pipeline(
                device,
                &self.composite_layout,
                entry,
                format,
                Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
            )
        };
        stats.pipelines += 1;
        self.composites.push((format, entry, pipeline));
        self.composites.len() - 1
    }

    fn full_screen_pipeline(
        &self,
        device: &RenderDevice,
        layout: &wgpu::PipelineLayout,
        fragment: &str,
        format: wgpu::TextureFormat,
        blend: Option<wgpu::BlendState>,
    ) -> wgpu::RenderPipeline {
        device
            .device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("regia draw2d full screen"),
                layout: Some(layout),
                vertex: wgpu::VertexState {
                    module: &self.shader,
                    entry_point: Some("vs_full"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &self.shader,
                    entry_point: Some(fragment),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                multiview_mask: None,
                cache: None,
            })
    }

    fn rebind(&mut self, device: &RenderDevice) {
        self.bind = bind_group(
            device,
            &self.bgl,
            &self.uniform,
            &self.sampler,
            &self.mono_view,
            &self.color_view,
        );
    }

    /// Records `runs` of the instances at the start of the instance buffer, one instanced draw
    /// each with its image slot bound (group 0 and the pipeline are already set); returns the
    /// draws recorded.
    fn draw_runs(&self, pass: &mut wgpu::RenderPass<'_>, runs: &[ImageRun]) -> u32 {
        let bytes = Draw2dList::INSTANCE_BYTES;
        let mut bound = None;
        for run in runs {
            let group = run
                .slot
                .and_then(|slot| self.images.get(usize::from(slot)))
                .unwrap_or(&self.blank_image);
            if bound != Some(run.slot) {
                pass.set_bind_group(1, group, &[]);
                bound = Some(run.slot);
            }
            // The run's instances start at offset 0 of the bound vertex buffer, so the draw needs
            // no base instance (not every downlevel backend has one).
            pass.set_vertex_buffer(
                0,
                self.buffer
                    .slice(u64::from(run.start) * bytes..u64::from(run.end) * bytes),
            );
            pass.draw(0..6, 0..run.end - run.start);
        }
        u32::try_from(runs.len()).unwrap_or(u32::MAX)
    }

    /// The index of `format`'s pipeline in `self.pipelines`, built on first use.
    fn pipeline(
        &mut self,
        device: &RenderDevice,
        format: wgpu::TextureFormat,
        stats: &mut Draw2dGpuStats,
    ) -> usize {
        if let Some(i) = self.pipelines.iter().position(|(f, _)| *f == format) {
            return i;
        }
        let attributes = wgpu::vertex_attr_array![
            0 => Float32x4, 1 => Float32x4, 2 => Float32x4, 3 => Float32x4, 4 => Float32x4
        ];
        let pipeline = device
            .device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("regia draw2d"),
                layout: Some(&self.layout),
                vertex: wgpu::VertexState {
                    module: &self.shader,
                    entry_point: Some("vs"),
                    compilation_options: Default::default(),
                    buffers: &[Some(wgpu::VertexBufferLayout {
                        array_stride: Draw2dList::INSTANCE_BYTES,
                        step_mode: wgpu::VertexStepMode::Instance,
                        attributes: &attributes,
                    })],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &self.shader,
                    entry_point: Some("fs"),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                primitive: wgpu::PrimitiveState {
                    topology: wgpu::PrimitiveTopology::TriangleList,
                    ..Default::default()
                },
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                multiview_mask: None,
                cache: None,
            });
        stats.pipelines += 1;
        self.pipelines.push((format, pipeline));
        self.pipelines.len() - 1
    }

    /// Uploads the frame's staged atlas pages; returns the bytes written.
    fn upload_pages(
        &mut self,
        device: &RenderDevice,
        frame: &mut Draw2dFrame,
        stats: &mut Draw2dGpuStats,
    ) -> u64 {
        let mut bytes = 0u64;
        let staged = frame.pages_len;
        frame.pages_len = 0;
        // A colour page past the colour array's layers grows it (and rebinds) first.
        let needed = frame.pages[..staged]
            .iter()
            .filter(|p| p.kind == 1)
            .map(|p| p.page + 1)
            .max()
            .unwrap_or(0);
        if needed > self.color_layers {
            let old_layers = std::mem::replace(&mut self.color_layers, ATLAS_PAGES);
            let grown = page_array(device, wgpu::TextureFormat::Rgba8UnormSrgb, self.color_layers);
            // A page is staged once, so the ones uploaded before move over. Submitted now: the page
            // writes below come after it.
            let mut encoder = device.device.create_command_encoder(&Default::default());
            encoder.copy_texture_to_texture(
                self.color.as_image_copy(),
                grown.as_image_copy(),
                wgpu::Extent3d {
                    width: PAGE_SIZE,
                    height: PAGE_SIZE,
                    depth_or_array_layers: old_layers,
                },
            );
            device.queue.submit([encoder.finish()]);
            self.color = grown;
            self.color_view = array_view(&self.color);
            stats.textures += 1;
            self.rebind(device);
            tracing::debug!(target: "regia_quick", "draw2d colour glyph pages grew to {}", self.color_layers);
        }
        for page in &frame.pages[..staged] {
            let (texture, bpp) = if page.kind == 1 {
                (&self.color, 4)
            } else {
                (&self.mono, 1)
            };
            if page.page >= ATLAS_PAGES || page.data.len() < (PAGE_SIZE * PAGE_SIZE) as usize * bpp {
                continue;
            }
            device.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d {
                        x: 0,
                        y: 0,
                        z: page.page,
                    },
                    aspect: wgpu::TextureAspect::All,
                },
                &page.data,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(PAGE_SIZE * bpp as u32),
                    rows_per_image: Some(PAGE_SIZE),
                },
                wgpu::Extent3d {
                    width: PAGE_SIZE,
                    height: PAGE_SIZE,
                    depth_or_array_layers: 1,
                },
            );
            bytes += page.data.len() as u64;
        }
        bytes
    }

    /// Uploads the frame's new images into their slots; returns the bytes written.
    fn upload_images(
        &mut self,
        device: &RenderDevice,
        frame: &mut Draw2dFrame,
        stats: &mut Draw2dGpuStats,
    ) -> u64 {
        if frame.images.is_empty() {
            return 0;
        }
        let mut bytes = 0u64;
        for (Draw2dImage(slot), image) in frame.images.drain(..) {
            let Some(target) = self.images.get_mut(usize::from(slot)) else {
                continue;
            };
            // Only this slot's bind group changes; the other slots keep theirs.
            let (view, written) = upload_image(device, &image);
            *target = image_bind_group(device, &self.image_bgl, &view);
            stats.textures += 1;
            bytes += written;
        }
        bytes
    }
}

fn bind_group(
    device: &RenderDevice,
    layout: &wgpu::BindGroupLayout,
    uniform: &wgpu::Buffer,
    sampler: &wgpu::Sampler,
    mono: &wgpu::TextureView,
    color: &wgpu::TextureView,
) -> wgpu::BindGroup {
    let entries = [
        wgpu::BindGroupEntry {
            binding: 0,
            resource: uniform.as_entire_binding(),
        },
        wgpu::BindGroupEntry {
            binding: 1,
            resource: wgpu::BindingResource::Sampler(sampler),
        },
        wgpu::BindGroupEntry {
            binding: 2,
            resource: wgpu::BindingResource::TextureView(mono),
        },
        wgpu::BindGroupEntry {
            binding: 3,
            resource: wgpu::BindingResource::TextureView(color),
        },
    ];
    device.device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("regia draw2d bg"),
        layout,
        entries: &entries,
    })
}

/// One image slot's bind group (group 1): the slot's texture.
fn image_bind_group(
    device: &RenderDevice,
    layout: &wgpu::BindGroupLayout,
    view: &wgpu::TextureView,
) -> wgpu::BindGroup {
    device.device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("regia draw2d image bg"),
        layout,
        entries: &[wgpu::BindGroupEntry {
            binding: 0,
            resource: wgpu::BindingResource::TextureView(view),
        }],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn instance(kind: f32, slot: f32) -> Draw2dInstance {
        Draw2dInstance {
            params: [kind, 0.0, 0.0, slot],
            ..Default::default()
        }
    }

    fn runs(instances: &[Draw2dInstance]) -> Vec<(u32, u32, Option<u8>)> {
        let mut runs = Vec::new();
        image_runs(instances, &mut runs);
        runs.iter().map(|r| (r.start, r.end, r.slot)).collect()
    }

    #[test]
    fn runs_break_only_where_an_image_samples_another_slot() {
        let (b, i) = (kind::BOX, kind::IMAGE);
        assert_eq!(runs(&[]), []);
        assert_eq!(runs(&[instance(b, 0.0), instance(b, 0.0)]), [(0, 2, None)]);
        // Boxes before the first image draw with that image's slot bound.
        assert_eq!(
            runs(&[
                instance(b, 0.0),
                instance(i, 7.0),
                instance(b, 0.0),
                instance(i, 7.0)
            ]),
            [(0, 4, Some(7))]
        );
        assert_eq!(
            runs(&[
                instance(i, 3.0),
                instance(b, 0.0),
                instance(i, 12.0),
                instance(i, 3.0),
                instance(kind::GLYPH, 0.0),
                instance(i, 3.0),
            ]),
            [(0, 2, Some(3)), (2, 3, Some(12)), (3, 6, Some(3))]
        );
        let sixteen: Vec<_> = (0..16).map(|s| instance(i, s as f32)).collect();
        let split = runs(&sixteen);
        assert_eq!(split.len(), 16);
        assert!(
            split
                .iter()
                .zip(0u8..)
                .all(|(r, s)| *r == (u32::from(s), u32::from(s) + 1, Some(s)))
        );
    }
}
