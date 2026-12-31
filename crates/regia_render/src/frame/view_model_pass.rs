// SPDX-License-Identifier: MPL-2.0
//! View-model color overlay (ADR-16445).
//!
//! Drawn after the world color and the outdoor pass, into the same color target, with a depth
//! buffer this pass clears. The world depth is left alone, so a view-model triangle cannot
//! intersect a wall. The frame uniform is a copy: the world's near plane and field of view stay
//! in `frame_buf`.

use std::collections::HashMap;

use regia_core::glam::Mat4;

use crate::parallel_finish::pass_cuts::SegmentedEncoder as _;
use crate::view_model::{VIEW_MODEL_OBJECT_TAG, ViewModelDraw, ViewModelSettings};

use super::FrameRenderer;

/// What the overlay draws into, and the camera numbers the world frame already chose.
pub(super) struct ViewModelColorInputs<'a> {
    /// Color target. The shaded image when the frame is linear HDR, otherwise the output.
    pub(super) color: Option<&'a wgpu::TextureView>,
    /// The frame's opaque color pipeline. `None` when this frame built no forward pipelines.
    pub(super) pipeline: Option<&'a wgpu::RenderPipeline>,
    /// The complete camera's aspect (a still tile keeps the full frame's aspect).
    pub(super) aspect: f32,
    /// Output viewport `(x, y, width, height)`.
    pub(super) viewport: [f32; 4],
    /// The color target is the internal HDR image.
    pub(super) linear_hdr: bool,
    /// Attachment width. Matches `color`.
    pub(super) depth_w: u32,
    /// Attachment height. Matches `color`.
    pub(super) depth_h: u32,
    /// Sub-pixel jitter already applied to the world projection. Zero when temporal AA is off.
    pub(super) jitter: [f32; 2],
    /// Color-pipeline sample count. The overlay is single-sample.
    pub(super) samples: u32,
    /// Temporal AA is resolving this frame, so the overlay must write motion too.
    pub(super) taau_on: bool,
    /// Objects that limit their motion blur are tagged this frame.
    pub(super) object_blur: bool,
}

impl<'a> ViewModelColorInputs<'a> {
    /// The overlay's inputs in a frame of `modes`. `color` is the shaded linear HDR image and
    /// the output: a linear HDR frame draws into the first, a display-referred one into the second.
    pub(super) fn new(
        modes: &super::steps::modes::FrameModes,
        (hdr, output): (Option<&'a wgpu::TextureView>, &'a wgpu::TextureView),
        pipeline: Option<&'a wgpu::RenderPipeline>,
        aspect: f32,
        (depth_w, depth_h): (u32, u32),
        samples: u32,
        object_blur: bool,
    ) -> Self {
        Self {
            color: if modes.linear_hdr { hdr } else { Some(output) },
            pipeline,
            aspect,
            viewport: modes.viewport,
            linear_hdr: modes.linear_hdr,
            depth_w,
            depth_h,
            jitter: modes.jitter,
            samples,
            taau_on: modes.taau_on,
            object_blur,
        }
    }
}

/// One view-model draw after its mesh, material and object uniform exist.
struct Prepared {
    vb: wgpu::Buffer,
    ib: wgpu::Buffer,
    first_index: u32,
    index_count: u32,
    base_vertex: i32,
    object_buf: wgpu::Buffer,
    object_bg: wgpu::BindGroup,
    object_key: super::ObjectUniformKey,
    object: super::ObjectData,
    needs_upload: bool,
    material_bg: wgpu::BindGroup,
    offsets: Vec<u32>,
    model: [[f32; 4]; 4],
    prev_model: [[f32; 4]; 4],
    entity_bits: u64,
    order: u32,
}

impl FrameRenderer {
    /// Replaces the overlay batch and remembers each draw's current model for the next frame.
    ///
    /// `draws[i].prev_model` is left as the caller set it. A camera cut later in the same
    /// `render_into` drops the remembered models; the color pass refills them when it draws.
    pub fn set_view_model_frame(&mut self, settings: ViewModelSettings, draws: Vec<ViewModelDraw>) {
        self.view_model_settings = settings;
        self.view_model_prev_models.clear();
        for draw in &draws {
            self.view_model_prev_models.insert(draw.entity_bits, draw.model);
        }
        self.view_model_batch = draws;
    }

    /// Models remembered from the previous `set_view_model_frame` (or the last drawn frame).
    pub(crate) fn view_model_prev_models(&self) -> &HashMap<u64, [[f32; 4]; 4]> {
        &self.view_model_prev_models
    }

    /// Allocates the overlay's frame uniform on the first non-empty batch.
    ///
    /// An empty batch drops the view bind group and leaves the buffer allocated, so a later
    /// batch does not allocate again. The buffer is not created until a batch needs it, so a
    /// scene with no view model allocates nothing here.
    pub(super) fn ensure_view_model_frame_buffer(&mut self, d: &wgpu::Device) {
        if self.view_model_batch.is_empty() {
            self.view_model_bg = None;
            return;
        }
        if self.view_model_frame_buf.is_none() {
            self.view_model_frame_buf = Some(super::make_buffer(
                d,
                "view model frame",
                std::mem::size_of::<super::LabFrame>() as u64,
                wgpu::BufferUsages::UNIFORM,
            ));
        }
    }

    /// Records the view-model color pass, or nothing when this frame cannot draw it.
    ///
    /// Clears any motion the previous frame stored. A multisampled frame, a missing color
    /// target or pipeline, or an empty batch records no pass and no motion.
    pub(super) fn record_view_model_color(
        &mut self,
        d: &wgpu::Device,
        q: &crate::device::TrackedQueue,
        encoder: &mut wgpu::CommandEncoder,
        inputs: &ViewModelColorInputs<'_>,
    ) {
        self.view_model_velocity.clear();
        self.view_model_velocity_instances.clear();
        self.view_model_velocity_mats = None;
        self.view_model_color_drew = false;

        let Some(color) = inputs.color else {
            return;
        };
        let Some(pipeline) = inputs.pipeline else {
            return;
        };
        if inputs.samples != 1 || self.view_model_batch.is_empty() || self.view_model_bg.is_none() {
            return;
        }
        let Some(submitted) = self.submitted_frame else {
            return;
        };

        let _span = tracing::info_span!("view_model").entered();
        let have_prev = self.have_prev_view_model_vp;
        let view = Mat4::from_cols_array_2d(&submitted.view);
        let mats = crate::view_model::overlay_matrices(
            view,
            self.view_model_settings.fov_y,
            self.view_model_settings.near,
            submitted.params[1],
            inputs.aspect,
            inputs.jitter,
            have_prev.then_some(self.prev_view_model_vp),
        );
        let now = self.frame_index;
        let mut prepared = Vec::new();
        for index in 0..self.view_model_batch.len() {
            let draw = self.view_model_batch[index].clone();
            // Only accepted draws occupy slots in the packed velocity buffer.
            let Ok(order) = u32::try_from(prepared.len()) else {
                continue;
            };
            let pin = super::FrameMesh::upload_pin(&draw.mesh, &draw.material);
            let mesh_key = pin.mesh_key;
            let mat_key = pin.material_key;
            if self.ensure_mesh(d, q, &pin, now, false).is_err() {
                continue;
            }
            if self
                .ensure_material(d, q, mat_key, draw.material.as_ref(), now)
                .is_err()
            {
                continue;
            }
            if self.skin_buf.is_none() && self.write_skin(d, &[]).is_err() {
                continue;
            }
            let object_key = super::scratch::object_uniform_key(VIEW_MODEL_OBJECT_TAG | u64::from(order), 0);
            self.ensure_object(d, object_key, now);
            let Some(mesh) = self.meshes.get(&mesh_key) else {
                continue;
            };
            if mesh.index_count == 0 {
                continue;
            }
            let vb = mesh.vb.clone();
            let ib = mesh.ib.clone();
            let first_index = mesh.first_index;
            let index_count = mesh.index_count;
            let base_vertex = mesh.base_vertex;
            let Some(material) = self.materials.get(&mat_key) else {
                continue;
            };
            let material_bg = material.bg.clone();
            let offsets = material.offsets().to_vec();
            let Some(entry) = self.objects.get(&object_key) else {
                continue;
            };
            let object = super::ObjectData {
                model: draw.model,
                skin: [0, super::LOD_DITHER_NONE.to_bits(), 0, 0],
            };
            let prev_model = if have_prev { draw.prev_model } else { draw.model };
            prepared.push(Prepared {
                vb,
                ib,
                first_index,
                index_count,
                base_vertex,
                object_buf: entry.buf.clone(),
                object_bg: entry.bg.clone(),
                object_key,
                needs_upload: entry.uploaded != Some(object),
                object,
                material_bg,
                offsets,
                model: draw.model,
                prev_model,
                entity_bits: draw.entity_bits,
                order,
            });
        }
        if prepared.is_empty() {
            return;
        }
        let texture_table = self.texture_table.as_mut().and_then(|table| {
            table.refresh(d);
            table.group().cloned()
        });

        let mut gpu = submitted;
        gpu.view_proj = mats.view_proj;
        gpu.unjittered_view_proj = mats.unjittered_view_proj;
        gpu.prev_view_proj = mats.prev_view_proj;
        gpu.params[0] = mats.near;
        gpu.params[2] = mats.fov_y;
        let Some(frame_buf) = self.view_model_frame_buf.clone() else {
            return;
        };
        self.belt
            .write(d, encoder, &frame_buf, 0, bytemuck::bytes_of(&gpu));
        for item in &prepared {
            if item.needs_upload {
                self.belt
                    .write(d, encoder, &item.object_buf, 0, bytemuck::bytes_of(&item.object));
                if let Some(entry) = self.objects.get_mut(&item.object_key) {
                    entry.uploaded = Some(item.object);
                }
            }
        }

        let Some(bg) = self.view_model_bg.clone() else {
            return;
        };
        let depth = self.view_model_depth_view(d, inputs.depth_w, inputs.depth_h);
        let (attach_w, attach_h) = (inputs.depth_w.max(1), inputs.depth_h.max(1));
        let draw_vp = if inputs.linear_hdr {
            [0.0, 0.0, attach_w as f32, attach_h as f32]
        } else {
            [
                inputs.viewport[0],
                inputs.viewport[1],
                inputs.viewport[2].max(1.0),
                inputs.viewport[3].max(1.0),
            ]
        };
        let sc_x = (draw_vp[0] as u32).min(attach_w - 1);
        let sc_y = (draw_vp[1] as u32).min(attach_h - 1);
        let sc_w = (draw_vp[2] as u32).clamp(1, attach_w - sc_x);
        let sc_h = (draw_vp[3] as u32).clamp(1, attach_h - sc_y);
        {
            let mut pass = encoder.segmented_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("view model"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: color,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &depth,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(1.0),
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(pipeline);
            pass.set_viewport(draw_vp[0], draw_vp[1], draw_vp[2], draw_vp[3], 0.0, 1.0);
            pass.set_scissor_rect(sc_x, sc_y, sc_w, sc_h);
            pass.set_bind_group(0, &bg, &[]);
            if let Some(table) = texture_table.as_ref() {
                pass.set_bind_group(crate::texture_table::TEXTURE_TABLE_GROUP, table, &[]);
            }
            for item in &prepared {
                pass.set_bind_group(1, &item.object_bg, &[]);
                pass.set_bind_group(2, &item.material_bg, &item.offsets);
                pass.set_vertex_buffer(0, item.vb.slice(..));
                pass.set_index_buffer(item.ib.slice(..), wgpu::IndexFormat::Uint32);
                pass.draw_indexed(
                    item.first_index..item.first_index + item.index_count,
                    item.base_vertex,
                    0..1,
                );
            }
        }

        self.view_model_color_drew = true;
        self.have_prev_view_model_vp = true;
        self.prev_view_model_vp = mats.unjittered_view_proj;
        self.view_model_prev_models.clear();
        for item in &prepared {
            self.view_model_prev_models.insert(item.entity_bits, item.model);
        }
        if inputs.taau_on {
            self.view_model_velocity_instances = prepared
                .iter()
                .map(|item| {
                    let code = if inputs.object_blur {
                        self.object_blur.whole_code(item.entity_bits)
                    } else {
                        0
                    };
                    crate::taau::VelocityObject::new(item.model, item.prev_model, None, item.order)
                        .with_blur_code(code)
                })
                .collect();
            self.view_model_velocity = prepared
                .iter()
                .map(|item| crate::taau::VelocityDraw {
                    vb: item.vb.clone(),
                    ib: item.ib.clone(),
                    index_count: item.index_count,
                    first_index: item.first_index,
                    base_vertex: item.base_vertex,
                    slot: item.order,
                    instances: 1,
                    cull_none: false,
                    skinned: false,
                    graph: None,
                    prev_vb: None,
                })
                .collect();
            self.view_model_velocity_mats = Some(crate::taau::ViewModelVelocityMats {
                jittered: mats.view_proj,
                unjittered: mats.unjittered_view_proj,
                prev: mats.prev_view_proj,
            });
        }
    }

    /// Depth cleared for this pass, recreated when the attachment size changes.
    fn view_model_depth_view(&mut self, d: &wgpu::Device, width: u32, height: u32) -> wgpu::TextureView {
        let width = width.max(1);
        let height = height.max(1);
        let stale = self
            .view_model_depth
            .as_ref()
            .is_none_or(|(w, h, _, _)| *w != width || *h != height);
        if stale {
            self.view_model_depth = None;
        }
        let (_, _, _, view) = self.view_model_depth.get_or_insert_with(|| {
            let (texture, view) = super::depth_target(d, width, height, "view model depth");
            (width, height, texture, view)
        });
        view.clone()
    }
}
