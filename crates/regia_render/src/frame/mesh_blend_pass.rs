// SPDX-License-Identifier: MIT
// Portions ported from Wicked Engine (https://github.com/turanszkij/WickedEngine, commit d801e9eab2),
// Copyright (c) 2026 Turánszki János, MIT licence.
// The prepare / expand / blend passes, rewritten against Regia's forward and visibility targets.
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND,
// EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
// MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT.
// IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
// DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR
// OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE
// OR OTHER DEALINGS IN THE SOFTWARE.

//! Screen-space mesh blend for one frame (ADR-16524). Allocates nothing unless `record` runs.

use crate::compile_budget::CompileDevice as _;
use crate::frame_work::counted::*;
use crate::mesh_blend::{self, IdUniform, MeshBlendParams, VisParams};

type VisBgKey = (
    wgpu::Buffer,
    wgpu::TextureView,
    wgpu::Buffer,
    u64,
    wgpu::Buffer,
    u64,
    wgpu::TextureView,
    wgpu::Buffer,
);

/// Cached bind groups for each mesh-blend stage so steady frames create zero bind groups.
#[derive(Default)]
struct MeshBlendBgs {
    id: crate::bind_cache::BindCache<wgpu::Buffer>,
    vis: crate::bind_cache::BindCache<VisBgKey>,
    prepare: crate::bind_cache::BindCache<(
        wgpu::Buffer,
        wgpu::TextureView,
        wgpu::TextureView,
        wgpu::TextureView,
    )>,
    expand: crate::bind_cache::BindCache<(
        wgpu::Buffer,
        wgpu::TextureView,
        wgpu::TextureView,
        wgpu::TextureView,
    )>,
    resolve: crate::bind_cache::BindCache<(
        wgpu::Buffer,
        wgpu::TextureView,
        wgpu::TextureView,
        wgpu::TextureView,
    )>,
    copy: crate::bind_cache::BindCache<wgpu::TextureView>,
}

/// GPU resources for the blend. Empty until a frame enables it.
#[derive(Default)]
pub(super) struct MeshBlendGpu {
    core: Option<Core>,
    color: Option<ColorPipes>,
    ids: Option<Target>,
    edge: [Option<Target>; 2],
    scratch: Option<Target>,
    params: Option<wgpu::Buffer>,
    vis_params: Option<wgpu::Buffer>,
    id_uniforms: Option<wgpu::Buffer>,
    packed: Option<wgpu::Buffer>,
    bgs: MeshBlendBgs,
    /// Id draws submitted by the last `record` (`0` when the pass did not run).
    #[cfg(test)]
    last_id_draws: u32,
}

impl MeshBlendGpu {
    /// Id draws the last `record` submitted. `0` when that pass did not run.
    #[cfg(test)]
    pub(super) fn last_id_draws(&self) -> u32 {
        self.last_id_draws
    }
}

struct Target {
    view: wgpu::TextureView,
    width: u32,
    height: u32,
    format: wgpu::TextureFormat,
}

struct Core {
    module: wgpu::ShaderModule,
    id_bgl: wgpu::BindGroupLayout,
    id_back: wgpu::RenderPipeline,
    id_none: wgpu::RenderPipeline,
    prepare_bgl: wgpu::BindGroupLayout,
    prepare: wgpu::ComputePipeline,
    expand_bgl: wgpu::BindGroupLayout,
    expand: wgpu::ComputePipeline,
    vis_bgl: wgpu::BindGroupLayout,
    vis: wgpu::ComputePipeline,
    blend_bgl: wgpu::BindGroupLayout,
    blend_layout: wgpu::PipelineLayout,
    copy_bgl: wgpu::BindGroupLayout,
    copy_layout: wgpu::PipelineLayout,
}

struct ColorPipes {
    format: wgpu::TextureFormat,
    blend: wgpu::RenderPipeline,
    copy: wgpu::RenderPipeline,
}

/// What `record` reads. The visibility sources are optional and only present when that
/// pass rasterized ids this frame.
pub(super) struct MeshBlendInputs<'a> {
    /// Material entries, for each draw's blend width.
    pub materials: &'a crate::key_hash::KeyMap<u64, super::MaterialEntry>,
    /// Meshes the id raster draws.
    pub meshes: &'a crate::key_hash::KeyMap<u64, super::MeshEntry>,
    /// The frame's draws. Skinned, morphed, animated and indirect draws are skipped.
    pub draws: &'a [super::Draw],
    /// The frame depth. The id pass tests `LessEqual` against it (standard Z).
    pub depth: &'a wgpu::TextureView,
    /// The opaque colour the forward pass wrote. The resolve writes every pixel of it.
    pub color: &'a wgpu::TextureView,
    /// Format of `color` and of the scratch target.
    pub color_format: wgpu::TextureFormat,
    /// The frame's view-projection.
    pub view_proj: [[f32; 4]; 4],
    /// Colour and depth width.
    pub width: u32,
    /// Colour and depth height.
    pub height: u32,
    /// Viewport the forward pass rasterized into (`x, y, width, height`).
    pub viewport: [f32; 4],
    /// Visibility-buffer ids, when that path ran at this size.
    pub vis: Option<crate::visbuffer::gpu::MeshBlendSources<'a>>,
}

struct IdDraw {
    mesh: u64,
    model: [[f32; 4]; 4],
    packed: u32,
    cull_off: bool,
}

/// Handles cloned out of `MeshBlendGpu` so the passes can record without borrowing it.
struct Armed<'a> {
    core: &'a Core,
    color: &'a ColorPipes,
    params: &'a wgpu::Buffer,
    id_uniforms: Option<&'a wgpu::Buffer>,
    packed: Option<&'a wgpu::Buffer>,
    vis_params: Option<&'a wgpu::Buffer>,
    views: Views,
}

/// What the `after_opaque` site hands the blend.
pub(super) struct MeshBlendSite<'a> {
    /// The frame's scene (the quality switch).
    pub scene: &'a super::FrameScene<'a>,
    /// The frame's modes and matrices.
    pub modes: &'a super::steps::modes::FrameModes,
    /// The frame's output.
    pub target: &'a super::FrameTarget<'a>,
    /// The frame's draws.
    pub draws: &'a [super::Draw],
    /// The single-sample frame depth.
    pub depth: &'a wgpu::TextureView,
    /// The forward pass's linear HDR color, `None` on a display-referred frame.
    pub hdr_view: Option<&'a wgpu::TextureView>,
    /// Format of the color the forward pass wrote.
    pub color_format: wgpu::TextureFormat,
    /// Color and depth size.
    pub size: (u32, u32),
    /// The color attachments' sample count.
    pub samples: u32,
}

impl super::FrameRenderer {
    /// Blends the opaque image at mesh seams (ADR-16524). Off, or an MSAA frame, records
    /// nothing, so the default forward frame does not allocate or change a pixel.
    pub(super) fn record_mesh_blend(
        &mut self,
        d: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        site: &MeshBlendSite<'_>,
    ) -> Result<(), crate::RenderError> {
        // The linear HDR target when the frame has one. Otherwise the output, and only when
        // that texture can be sampled: a swapchain cannot.
        let output_sampleable = site
            .target
            .color
            .is_some_and(|tex| tex.usage().contains(wgpu::TextureUsages::TEXTURE_BINDING));
        let blend_color = match site.hdr_view {
            Some(view) => Some(view),
            None if output_sampleable => Some(site.target.view),
            None => None,
        };
        let Some(color) = blend_color else {
            return Ok(());
        };
        if !site.scene.quality.mesh_blend || site.samples != 1 {
            return Ok(());
        }
        let modes = site.modes;
        let viewport = if modes.linear_hdr {
            [0.0, 0.0, modes.internal_w as f32, modes.internal_h as f32]
        } else {
            modes.viewport
        };
        record(
            &mut self.mesh_blend,
            d,
            &mut self.belt,
            encoder,
            &MeshBlendInputs {
                materials: &self.materials,
                meshes: &self.meshes,
                draws: site.draws,
                depth: site.depth,
                color,
                color_format: site.color_format,
                view_proj: modes.view_proj.to_cols_array_2d(),
                width: site.size.0,
                height: site.size.1,
                viewport,
                vis: self.visbuffer.mesh_blend_sources(),
            },
        )
    }
}

/// Records the blend. The caller runs this only when the profile flag is on and the frame
/// is single-sample, so a default frame neither allocates nor changes a pixel.
fn record(
    gpu: &mut MeshBlendGpu,
    device: &wgpu::Device,
    belt: &mut crate::staging::StagingBelt,
    encoder: &mut wgpu::CommandEncoder,
    inputs: &MeshBlendInputs<'_>,
) -> Result<(), crate::RenderError> {
    if inputs.width == 0 || inputs.height == 0 || inputs.width > 65535 || inputs.height > 65535 {
        return Ok(());
    }
    let id_draws = collect_draws(inputs);
    let vis_here = inputs.vis.as_ref().is_some_and(|vis| {
        vis.width == inputs.width && vis.height == inputs.height && !vis.material_keys.is_empty()
    });
    // A zero width and a frame with no visibility ids leave the image alone.
    if id_draws.is_empty() && !vis_here {
        #[cfg(test)]
        {
            gpu.last_id_draws = 0;
        }
        return Ok(());
    }
    let _span = tracing::info_span!("mesh_blend", width = inputs.width, height = inputs.height).entered();
    gpu.ensure(device, inputs.width, inputs.height, inputs.color_format)?;
    #[cfg(test)]
    {
        gpu.last_id_draws = id_draws.len() as u32;
    }
    upload_draws(gpu, device, belt, encoder, inputs.view_proj, &id_draws);
    {
        let Some(params) = gpu.params.as_ref() else {
            return Ok(());
        };
        write_params(device, belt, encoder, params, inputs.width, inputs.height, 0);
    }
    let vis_table = stage_vis(gpu, device, belt, encoder, inputs);
    let mut bgs = std::mem::take(&mut gpu.bgs);
    if let Some(armed) = Armed::from(gpu) {
        record_ids(encoder, device, inputs, &armed, &mut bgs, &id_draws);
        if let Some(table) = vis_table.as_ref() {
            dispatch_vis(encoder, device, inputs, &armed, &mut bgs, table);
        }
        record_flood(device, belt, encoder, inputs, &armed, &mut bgs);
        record_resolve(encoder, device, inputs, &armed, &mut bgs);
    }
    gpu.bgs = bgs;
    Ok(())
}

fn collect_draws(inputs: &MeshBlendInputs<'_>) -> Vec<IdDraw> {
    let mut out = Vec::new();
    for (index, draw) in inputs.draws.iter().enumerate() {
        if !draw.visible
            || draw.vis
            || draw.joint_count != 0
            || draw.alpha_mode != crate::lab_frame::ALPHA_OPAQUE
            || draw.morphed
            || draw.graph_vertex
            || draw.animated
            || !draw.rigid
            || draw.indirect.is_some()
        {
            continue;
        }
        let Some(material) = inputs.materials.get(&draw.material) else {
            continue;
        };
        let width = material.mesh_blend_px.min(mesh_blend::MAX_BLEND_PX);
        if width == 0 {
            continue;
        }
        let Some(mesh) = inputs.meshes.get(&draw.mesh) else {
            continue;
        };
        if mesh.indices().is_empty() {
            continue;
        }
        let object = (index as u32).saturating_add(1);
        let packed = mesh_blend::pack_blend_id(object, width);
        if packed == 0 {
            continue;
        }
        out.push(IdDraw {
            mesh: draw.mesh,
            model: draw.model,
            packed,
            cull_off: draw.cull_off,
        });
    }
    out
}

fn upload_draws(
    gpu: &mut MeshBlendGpu,
    device: &wgpu::Device,
    belt: &mut crate::staging::StagingBelt,
    encoder: &mut wgpu::CommandEncoder,
    view_proj: [[f32; 4]; 4],
    draws: &[IdDraw],
) {
    if draws.is_empty() {
        return;
    }
    let stride = id_stride(device);
    let bytes = (draws.len() as u64).saturating_mul(u64::from(stride));
    ensure_buffer(
        device,
        &mut gpu.id_uniforms,
        "mesh blend ids",
        bytes,
        uniform_usage(),
    );
    let Some(buffer) = gpu.id_uniforms.as_ref() else {
        return;
    };
    for (i, draw) in draws.iter().enumerate() {
        let block = IdUniform {
            view_proj,
            model: draw.model,
            packed: draw.packed,
            _pad0: 0,
            _pad1: 0,
            _pad2: 0,
        };
        let offset = (i as u64).saturating_mul(u64::from(stride));
        belt.write(device, encoder, buffer, offset, bytemuck::bytes_of(&block));
    }
}

fn write_params(
    device: &wgpu::Device,
    belt: &mut crate::staging::StagingBelt,
    encoder: &mut wgpu::CommandEncoder,
    buffer: &wgpu::Buffer,
    width: u32,
    height: u32,
    step: u32,
) {
    let params = MeshBlendParams {
        size_x: width,
        size_y: height,
        step,
        depth_gate: mesh_blend::DEPTH_GATE,
    };
    belt.write(device, encoder, buffer, 0, bytemuck::bytes_of(&params));
}

impl<'a> Armed<'a> {
    fn from(gpu: &'a MeshBlendGpu) -> Option<Self> {
        Some(Self {
            core: gpu.core.as_ref()?,
            color: gpu.color.as_ref()?,
            params: gpu.params.as_ref()?,
            id_uniforms: gpu.id_uniforms.as_ref(),
            packed: gpu.packed.as_ref(),
            vis_params: gpu.vis_params.as_ref(),
            views: Views::from(gpu)?,
        })
    }
}

struct Views {
    ids: wgpu::TextureView,
    edge0: wgpu::TextureView,
    edge1: wgpu::TextureView,
    scratch: wgpu::TextureView,
}

impl Views {
    fn from(gpu: &MeshBlendGpu) -> Option<Self> {
        Some(Self {
            ids: gpu.ids.as_ref()?.view.clone(),
            edge0: gpu.edge[0].as_ref()?.view.clone(),
            edge1: gpu.edge[1].as_ref()?.view.clone(),
            scratch: gpu.scratch.as_ref()?.view.clone(),
        })
    }
}

fn stage_vis(
    gpu: &mut MeshBlendGpu,
    device: &wgpu::Device,
    belt: &mut crate::staging::StagingBelt,
    encoder: &mut wgpu::CommandEncoder,
    inputs: &MeshBlendInputs<'_>,
) -> Option<u32> {
    let vis = inputs.vis.as_ref()?;
    if vis.width != inputs.width || vis.height != inputs.height || vis.material_keys.is_empty() {
        return None;
    }
    let mut table = Vec::with_capacity(vis.material_keys.len());
    for (i, key) in vis.material_keys.iter().enumerate() {
        let width = inputs
            .materials
            .get(key)
            .map(|m| m.mesh_blend_px.min(mesh_blend::MAX_BLEND_PX))
            .unwrap_or(0);
        let object = 0x0080_0000 | ((i as u32).saturating_add(1) & 0x007f_ffff);
        table.push(mesh_blend::pack_blend_id(object, width));
    }
    let bytes = (table.len() as u64).saturating_mul(4).max(4);
    ensure_buffer(
        device,
        &mut gpu.packed,
        "mesh blend packed",
        bytes,
        storage_usage(),
    );
    ensure_buffer(
        device,
        &mut gpu.vis_params,
        "mesh blend vis params",
        16,
        uniform_usage(),
    );
    let packed = gpu.packed.as_ref()?;
    let vis_params = gpu.vis_params.as_ref()?;
    belt.write(device, encoder, packed, 0, bytemuck::cast_slice(&table));
    let block = VisParams {
        capacity: vis.capacity,
        _pad0: 0,
        _pad1: 0,
        _pad2: 0,
    };
    belt.write(device, encoder, vis_params, 0, bytemuck::bytes_of(&block));
    Some(vis.capacity)
}

fn record_ids(
    encoder: &mut wgpu::CommandEncoder,
    device: &wgpu::Device,
    inputs: &MeshBlendInputs<'_>,
    armed: &Armed<'_>,
    bgs: &mut MeshBlendBgs,
    draws: &[IdDraw],
) {
    let bg = armed.id_uniforms.map(|buffer| {
        bgs.id.get_or_insert_with(buffer.clone(), || {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("mesh blend id"),
                layout: &armed.core.id_bgl,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer,
                        offset: 0,
                        size: std::num::NonZeroU64::new(std::mem::size_of::<IdUniform>() as u64),
                    }),
                }],
            })
        })
    });
    let mut pass = encoder.counted_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("mesh blend ids"),
        color_attachments: &[Some(color_attach(
            &armed.views.ids,
            wgpu::LoadOp::Clear(wgpu::Color::BLACK),
        ))],
        depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
            view: inputs.depth,
            depth_ops: Some(wgpu::Operations {
                load: wgpu::LoadOp::Load,
                store: wgpu::StoreOp::Store,
            }),
            stencil_ops: None,
        }),
        timestamp_writes: None,
        occlusion_query_set: None,
        multiview_mask: None,
    });
    let (vx, vy, vw, vh) = (
        inputs.viewport[0],
        inputs.viewport[1],
        inputs.viewport[2].max(1.0),
        inputs.viewport[3].max(1.0),
    );
    pass.set_viewport(vx, vy, vw, vh, 0.0, 1.0);
    let sx = (vx.max(0.0) as u32).min(inputs.width.saturating_sub(1));
    let sy = (vy.max(0.0) as u32).min(inputs.height.saturating_sub(1));
    let sw = (vw as u32).clamp(1, inputs.width - sx);
    let sh = (vh as u32).clamp(1, inputs.height - sy);
    pass.set_scissor_rect(sx, sy, sw, sh);
    let Some(bg) = bg.as_ref() else {
        return;
    };
    if draws.is_empty() {
        return;
    }
    let stride = id_stride(device);
    for (i, draw) in draws.iter().enumerate() {
        let Some(mesh) = inputs.meshes.get(&draw.mesh) else {
            continue;
        };
        let pipeline = if draw.cull_off {
            &armed.core.id_none
        } else {
            &armed.core.id_back
        };
        pass.counted_set_pipeline(pipeline);
        pass.set_vertex_buffer(0, mesh.vb.slice(..));
        pass.set_index_buffer(mesh.ib.slice(..), wgpu::IndexFormat::Uint32);
        let offset = (i as u32).saturating_mul(stride);
        pass.counted_set_bind_group(0, bg, &[offset]);
        pass.counted_draw_indexed(mesh.indices(), mesh.base_vertex, 0..1);
    }
}

fn dispatch_vis(
    encoder: &mut wgpu::CommandEncoder,
    device: &wgpu::Device,
    inputs: &MeshBlendInputs<'_>,
    armed: &Armed<'_>,
    bgs: &mut MeshBlendBgs,
    _capacity: &u32,
) {
    let (Some(vis), Some(packed), Some(vis_params)) = (inputs.vis.as_ref(), armed.packed, armed.vis_params)
    else {
        return;
    };
    let limit = device.limits().max_storage_buffer_binding_size;
    let cluster_bytes = mesh_blend::storage_bind_bytes(vis.clusters.size(), limit, 8);
    let packed_bytes = mesh_blend::storage_bind_bytes(packed.size(), limit, 4);
    let (Some(cluster_bytes), Some(packed_bytes)) = (
        std::num::NonZeroU64::new(cluster_bytes),
        std::num::NonZeroU64::new(packed_bytes),
    ) else {
        return;
    };
    let key = (
        armed.params.clone(),
        vis.ids.clone(),
        vis.clusters.clone(),
        cluster_bytes.get(),
        packed.clone(),
        packed_bytes.get(),
        armed.views.ids.clone(),
        vis_params.clone(),
    );
    let bg = bgs.vis.get_or_insert_with(key, || {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("mesh blend vis"),
            layout: &armed.core.vis_bgl,
            entries: &[
                buf_entry(1, armed.params, std::num::NonZeroU64::new(16)),
                tex_entry(8, vis.ids),
                storage_slice(9, vis.clusters, cluster_bytes),
                storage_slice(10, packed, packed_bytes),
                tex_entry(11, &armed.views.ids),
                buf_entry(12, vis_params, std::num::NonZeroU64::new(16)),
            ],
        })
    });
    dispatch(encoder, &armed.core.vis, &bg, inputs.width, inputs.height);
}

fn record_flood(
    device: &wgpu::Device,
    belt: &mut crate::staging::StagingBelt,
    encoder: &mut wgpu::CommandEncoder,
    inputs: &MeshBlendInputs<'_>,
    armed: &Armed<'_>,
    bgs: &mut MeshBlendBgs,
) {
    let params = armed.params;
    let prep_key = (
        params.clone(),
        armed.views.ids.clone(),
        inputs.depth.clone(),
        armed.views.edge0.clone(),
    );
    let prepare_bg = bgs.prepare.get_or_insert_with(prep_key, || {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("mesh blend prepare"),
            layout: &armed.core.prepare_bgl,
            entries: &[
                buf_entry(1, params, std::num::NonZeroU64::new(16)),
                tex_entry(2, &armed.views.ids),
                tex_entry(3, inputs.depth),
                tex_entry(5, &armed.views.edge0),
            ],
        })
    });
    dispatch(
        encoder,
        &armed.core.prepare,
        &prepare_bg,
        inputs.width,
        inputs.height,
    );
    let to_edge1 = bgs.expand.get_or_insert_with(
        (
            params.clone(),
            armed.views.ids.clone(),
            armed.views.edge0.clone(),
            armed.views.edge1.clone(),
        ),
        || {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("mesh blend expand"),
                layout: &armed.core.expand_bgl,
                entries: &[
                    buf_entry(1, params, std::num::NonZeroU64::new(16)),
                    tex_entry(2, &armed.views.ids),
                    tex_entry(4, &armed.views.edge0),
                    tex_entry(5, &armed.views.edge1),
                ],
            })
        },
    );
    let to_edge0 = bgs.expand.get_or_insert_with(
        (
            params.clone(),
            armed.views.ids.clone(),
            armed.views.edge1.clone(),
            armed.views.edge0.clone(),
        ),
        || {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("mesh blend expand"),
                layout: &armed.core.expand_bgl,
                entries: &[
                    buf_entry(1, params, std::num::NonZeroU64::new(16)),
                    tex_entry(2, &armed.views.ids),
                    tex_entry(4, &armed.views.edge1),
                    tex_entry(5, &armed.views.edge0),
                ],
            })
        },
    );
    let steps = [8u32, 4, 2, 1];
    for (i, step) in steps.iter().enumerate() {
        write_params(device, belt, encoder, params, inputs.width, inputs.height, *step);
        let bg = if i.is_multiple_of(2) { &to_edge1 } else { &to_edge0 };
        dispatch(encoder, &armed.core.expand, bg, inputs.width, inputs.height);
    }
}

fn record_resolve(
    encoder: &mut wgpu::CommandEncoder,
    device: &wgpu::Device,
    inputs: &MeshBlendInputs<'_>,
    armed: &Armed<'_>,
    bgs: &mut MeshBlendBgs,
) {
    let blend_key = (
        armed.params.clone(),
        armed.views.ids.clone(),
        inputs.color.clone(),
        armed.views.edge0.clone(),
    );
    let blend_bg = bgs.resolve.get_or_insert_with(blend_key, || {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("mesh blend resolve"),
            layout: &armed.core.blend_bgl,
            entries: &[
                buf_entry(1, armed.params, std::num::NonZeroU64::new(16)),
                tex_entry(2, &armed.views.ids),
                tex_entry(6, inputs.color),
                tex_entry(7, &armed.views.edge0),
            ],
        })
    });
    fullscreen(
        encoder,
        &armed.color.blend,
        &blend_bg,
        &armed.views.scratch,
        "mesh blend resolve",
    );
    let copy_bg = bgs.copy.get_or_insert_with(armed.views.scratch.clone(), || {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("mesh blend copy"),
            layout: &armed.core.copy_bgl,
            entries: &[tex_entry(13, &armed.views.scratch)],
        })
    });
    fullscreen(
        encoder,
        &armed.color.copy,
        &copy_bg,
        inputs.color,
        "mesh blend copy",
    );
}

fn fullscreen(
    encoder: &mut wgpu::CommandEncoder,
    pipeline: &wgpu::RenderPipeline,
    bg: &wgpu::BindGroup,
    target: &wgpu::TextureView,
    label: &str,
) {
    let mut pass = encoder.counted_render_pass(&wgpu::RenderPassDescriptor {
        label: Some(label),
        color_attachments: &[Some(color_attach(target, wgpu::LoadOp::Load))],
        depth_stencil_attachment: None,
        timestamp_writes: None,
        occlusion_query_set: None,
        multiview_mask: None,
    });
    pass.counted_set_pipeline(pipeline);
    pass.counted_set_bind_group(0, bg, &[]);
    pass.counted_draw(0..3, 0..1);
}

fn dispatch(
    encoder: &mut wgpu::CommandEncoder,
    pipeline: &wgpu::ComputePipeline,
    bg: &wgpu::BindGroup,
    width: u32,
    height: u32,
) {
    let mut pass = encoder.counted_compute_pass(&wgpu::ComputePassDescriptor {
        label: Some("mesh blend"),
        timestamp_writes: None,
    });
    pass.counted_set_pipeline(pipeline);
    pass.counted_set_bind_group(0, bg, &[]);
    pass.counted_dispatch(width.div_ceil(8), height.div_ceil(8), 1);
}

impl MeshBlendGpu {
    fn ensure(
        &mut self,
        device: &wgpu::Device,
        width: u32,
        height: u32,
        format: wgpu::TextureFormat,
    ) -> Result<(), crate::RenderError> {
        if self.core.is_none() {
            self.core = Some(Core::new(device)?);
        }
        let rebuild_color = self.color.as_ref().is_none_or(|c| c.format != format);
        if rebuild_color {
            let Some(core) = self.core.as_ref() else {
                return Ok(());
            };
            self.color = Some(ColorPipes {
                format,
                blend: color_pipeline(
                    device,
                    &core.module,
                    &core.blend_layout,
                    "fs_blend",
                    format,
                    "mesh blend resolve",
                ),
                copy: color_pipeline(
                    device,
                    &core.module,
                    &core.copy_layout,
                    "fs_copy",
                    format,
                    "mesh blend copy",
                ),
            });
        }
        let same = self
            .ids
            .as_ref()
            .is_some_and(|t| t.width == width && t.height == height)
            && self.scratch.as_ref().is_some_and(|t| t.format == format);
        if !same {
            self.ids = Some(target(
                device,
                "mesh blend ids",
                width,
                height,
                wgpu::TextureFormat::R32Uint,
                id_usage(),
            ));
            self.edge[0] = Some(target(
                device,
                "mesh blend edge 0",
                width,
                height,
                wgpu::TextureFormat::R32Uint,
                edge_usage(),
            ));
            self.edge[1] = Some(target(
                device,
                "mesh blend edge 1",
                width,
                height,
                wgpu::TextureFormat::R32Uint,
                edge_usage(),
            ));
            self.scratch = Some(target(
                device,
                "mesh blend scratch",
                width,
                height,
                format,
                scratch_usage(),
            ));
        }
        ensure_buffer(device, &mut self.params, "mesh blend params", 16, uniform_usage());
        Ok(())
    }
}

impl Core {
    fn new(device: &wgpu::Device) -> Result<Self, crate::RenderError> {
        let defs = std::collections::HashMap::<String, naga_oil::compose::ShaderDefValue>::new();
        let module = super::pipelines::shader_module(
            device,
            "mesh blend",
            include_str!("../../shaders/mesh_blend.wgsl"),
            "mesh_blend.wgsl",
            defs,
        )?;
        let id_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("mesh blend id"),
            entries: &[uniform_entry(
                0,
                wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
                true,
                144,
            )],
        });
        let id_layout = layout(device, "mesh blend id", &id_bgl);
        let id_pipe = |cull: Option<wgpu::Face>, label: &str| {
            device.compile_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(label),
                layout: Some(&id_layout),
                vertex: wgpu::VertexState {
                    module: &module,
                    entry_point: Some("vs_id"),
                    buffers: &[Some(crate::lab_frame::LabVertex::layout())],
                    compilation_options: Default::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: &module,
                    entry_point: Some("fs_id"),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: wgpu::TextureFormat::R32Uint,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                    compilation_options: Default::default(),
                }),
                primitive: wgpu::PrimitiveState {
                    topology: wgpu::PrimitiveTopology::TriangleList,
                    cull_mode: cull,
                    ..Default::default()
                },
                depth_stencil: Some(wgpu::DepthStencilState {
                    format: wgpu::TextureFormat::Depth32Float,
                    depth_write_enabled: Some(false),
                    // Standard Z (near 0). A second vertex shader is not bit-identical to the
                    // depth pass, so Equal rejects the surface. LessEqual plus a closer bias
                    // accepts it and still loses to a nearer mesh.
                    depth_compare: Some(wgpu::CompareFunction::LessEqual),
                    stencil: wgpu::StencilState::default(),
                    bias: wgpu::DepthBiasState {
                        constant: -4,
                        slope_scale: -1.0,
                        clamp: 0.0,
                    },
                }),
                multisample: wgpu::MultisampleState::default(),
                multiview_mask: None,
                cache: crate::pipeline_cache::cache_for(device).as_deref(),
            })
        };
        let prepare_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("mesh blend prepare"),
            entries: &[
                uniform_entry(1, wgpu::ShaderStages::COMPUTE, false, 16),
                uint_tex(2, wgpu::ShaderStages::COMPUTE),
                depth_tex(3),
                storage_tex(5),
            ],
        });
        let prepare_layout = layout(device, "mesh blend prepare", &prepare_bgl);
        let expand_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("mesh blend expand"),
            entries: &[
                uniform_entry(1, wgpu::ShaderStages::COMPUTE, false, 16),
                uint_tex(2, wgpu::ShaderStages::COMPUTE),
                uint_tex(4, wgpu::ShaderStages::COMPUTE),
                storage_tex(5),
            ],
        });
        let expand_layout = layout(device, "mesh blend expand", &expand_bgl);
        let vis_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("mesh blend vis"),
            entries: &[
                uniform_entry(1, wgpu::ShaderStages::COMPUTE, false, 16),
                uint_tex(8, wgpu::ShaderStages::COMPUTE),
                storage_buf(9),
                storage_buf(10),
                storage_tex(11),
                uniform_entry(12, wgpu::ShaderStages::COMPUTE, false, 16),
            ],
        });
        let vis_layout = layout(device, "mesh blend vis", &vis_bgl);
        let blend_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("mesh blend resolve"),
            entries: &[
                // `fs_blend` calls `inside`, which reads `params`.
                uniform_entry(1, wgpu::ShaderStages::FRAGMENT, false, 16),
                uint_tex(2, wgpu::ShaderStages::FRAGMENT),
                float_tex(6),
                uint_tex(7, wgpu::ShaderStages::FRAGMENT),
            ],
        });
        let blend_layout = layout(device, "mesh blend resolve", &blend_bgl);
        let copy_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("mesh blend copy"),
            entries: &[float_tex_at(13)],
        });
        let copy_layout = layout(device, "mesh blend copy", &copy_bgl);
        Ok(Self {
            prepare: compute(
                device,
                &module,
                &prepare_layout,
                "cs_prepare",
                "mesh blend prepare",
            ),
            expand: compute(device, &module, &expand_layout, "cs_expand", "mesh blend expand"),
            vis: compute(device, &module, &vis_layout, "cs_from_vis", "mesh blend vis"),
            id_back: id_pipe(Some(wgpu::Face::Back), "mesh blend id back"),
            id_none: id_pipe(None, "mesh blend id none"),
            module,
            id_bgl,
            prepare_bgl,
            expand_bgl,
            vis_bgl,
            blend_bgl,
            blend_layout,
            copy_bgl,
            copy_layout,
        })
    }
}

fn color_pipeline(
    device: &wgpu::Device,
    module: &wgpu::ShaderModule,
    layout: &wgpu::PipelineLayout,
    entry: &str,
    format: wgpu::TextureFormat,
    label: &str,
) -> wgpu::RenderPipeline {
    device.compile_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module,
            entry_point: Some("vs_full"),
            buffers: &[],
            compilation_options: Default::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module,
            entry_point: Some(entry),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: None,
                write_mask: wgpu::ColorWrites::ALL,
            })],
            compilation_options: Default::default(),
        }),
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: crate::pipeline_cache::cache_for(device).as_deref(),
    })
}

fn compute(
    device: &wgpu::Device,
    module: &wgpu::ShaderModule,
    layout: &wgpu::PipelineLayout,
    entry: &str,
    label: &str,
) -> wgpu::ComputePipeline {
    device.compile_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some(label),
        layout: Some(layout),
        module,
        entry_point: Some(entry),
        compilation_options: Default::default(),
        cache: crate::pipeline_cache::cache_for(device).as_deref(),
    })
}

fn layout(device: &wgpu::Device, label: &str, bgl: &wgpu::BindGroupLayout) -> wgpu::PipelineLayout {
    device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some(label),
        bind_group_layouts: &[Some(bgl)],
        immediate_size: 0,
    })
}

fn target(
    device: &wgpu::Device,
    label: &str,
    width: u32,
    height: u32,
    format: wgpu::TextureFormat,
    usage: wgpu::TextureUsages,
) -> Target {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    Target {
        view,
        width,
        height,
        format,
    }
}

fn ensure_buffer(
    device: &wgpu::Device,
    slot: &mut Option<wgpu::Buffer>,
    label: &str,
    size: u64,
    usage: wgpu::BufferUsages,
) {
    let size = size.max(16).next_multiple_of(16);
    if slot.as_ref().is_some_and(|buffer| buffer.size() >= size) {
        return;
    }
    *slot = Some(device.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size,
        usage,
        mapped_at_creation: false,
    }));
}

fn id_stride(device: &wgpu::Device) -> u32 {
    device.limits().min_uniform_buffer_offset_alignment.max(256)
}

fn uniform_usage() -> wgpu::BufferUsages {
    wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST
}

fn storage_usage() -> wgpu::BufferUsages {
    wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST
}

fn id_usage() -> wgpu::TextureUsages {
    wgpu::TextureUsages::RENDER_ATTACHMENT
        | wgpu::TextureUsages::STORAGE_BINDING
        | wgpu::TextureUsages::TEXTURE_BINDING
}

fn edge_usage() -> wgpu::TextureUsages {
    wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::TEXTURE_BINDING
}

fn scratch_usage() -> wgpu::TextureUsages {
    wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING
}

fn color_attach(
    view: &wgpu::TextureView,
    load: wgpu::LoadOp<wgpu::Color>,
) -> wgpu::RenderPassColorAttachment<'_> {
    wgpu::RenderPassColorAttachment {
        view,
        depth_slice: None,
        resolve_target: None,
        ops: wgpu::Operations {
            load,
            store: wgpu::StoreOp::Store,
        },
    }
}

fn uniform_entry(
    binding: u32,
    visibility: wgpu::ShaderStages,
    dynamic: bool,
    size: u64,
) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: dynamic,
            min_binding_size: std::num::NonZeroU64::new(size),
        },
        count: None,
    }
}

fn uint_tex(binding: u32, visibility: wgpu::ShaderStages) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Uint,
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    }
}

fn depth_tex(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Depth,
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    }
}

fn float_tex(binding: u32) -> wgpu::BindGroupLayoutEntry {
    float_tex_at(binding)
}

fn float_tex_at(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: false },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    }
}

fn storage_tex(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::StorageTexture {
            access: wgpu::StorageTextureAccess::WriteOnly,
            format: wgpu::TextureFormat::R32Uint,
            view_dimension: wgpu::TextureViewDimension::D2,
        },
        count: None,
    }
}

fn storage_buf(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Storage { read_only: true },
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

fn buf_entry(
    binding: u32,
    buffer: &wgpu::Buffer,
    size: Option<std::num::NonZeroU64>,
) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
            buffer,
            offset: 0,
            size,
        }),
    }
}

fn tex_entry(binding: u32, view: &wgpu::TextureView) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: wgpu::BindingResource::TextureView(view),
    }
}

fn storage_slice(
    binding: u32,
    buffer: &wgpu::Buffer,
    size: std::num::NonZeroU64,
) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
            buffer,
            offset: 0,
            size: Some(size),
        }),
    }
}
