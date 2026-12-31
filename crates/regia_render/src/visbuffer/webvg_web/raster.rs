// SPDX-License-Identifier: MPL-2.0
//! GPU side of the web visibility path (`docs/specs/147-web-virtual-geometry.md` § 5,
//! ADR-16978): the device gate, the two rasters and the buffers of one open pack.
//!
//! A frame is one render pass for the hardware clusters (an indirect draw whose `firstInstance`
//! is 0), then the compute raster's round for the small ones and its merge into the same ID and
//! depth targets. Selection happens on the CPU (`webvg_web::select`), so no stage binds more than
//! seven storage buffers and nothing here needs a 64-bit atomic, a timestamp query, `shader-f16`
//! or subgroups.
//!
//! [`WebvgVisibility::new`] checks the device before it creates anything: below the WebGPU core
//! minimums it returns the limits report and no pipeline exists.

use super::software::{SoftwareBindings, SoftwareRaster, SoftwareRound, SoftwareView};
use super::sway::SWAY_TABLE_BYTES;
use super::{
    GpuInstance, RasterParams, VIS_FORMAT, buffer_entry, id_fill_pipeline, make_buffer, module, storage,
    whole,
};
use crate::RenderError;
use crate::device::{TrackedDevice, TrackedQueue};
use crate::frame_work::counted::*;
use crate::visbuffer::meshlet::Meshlet;
use crate::visbuffer::webvg_web::draw::{
    WEBVG_STATE_WORDS, WebvgDrawArgs, WebvgDrawList, build_draw_list, web_cluster_capacity,
    web_cluster_list_entries,
};
use crate::visbuffer::webvg_web::limits::{
    WebvgLimit, WebvgLimitShortfall, WebvgLimitsReport, check_webvg_device,
};
use crate::visbuffer::webvg_web::select::{WebvgInstance, WebvgSelection};
use crate::visbuffer::webvg_web::session::WebvgPageUpload;

/// Why the web visibility path could not be made or used.
#[derive(Debug, thiserror::Error)]
pub enum WebvgVisibilityError {
    /// The device is below the path's minimums (`webvg_limits`).
    #[error("webvg_limits: {}", .0.describe())]
    Limits(WebvgLimitsReport),
    /// A shader of the path failed to build.
    #[error("web visibility pipelines: {0}")]
    Render(#[from] RenderError),
    /// A frame or an upload was asked for with no pack open.
    #[error("no pack is open on the web visibility path")]
    NoPack,
    /// An upload reaches past the arena or the cluster table of the open pack.
    #[error("page {page_id} does not fit the buffers of the open pack")]
    PageOutOfRange {
        /// The page.
        page_id: u32,
    },
}

impl WebvgVisibilityError {
    /// The spec 147 § 5.3 code, where the error has one.
    #[must_use]
    pub fn code(&self) -> Option<&'static str> {
        match self {
            Self::Limits(report) => report.code(),
            Self::Render(_) | Self::NoPack | Self::PageOutOfRange { .. } => None,
        }
    }
}

/// The targets a frame writes: an `R32Uint` ID target and a `Depth32Float` depth, both of
/// `width × height` pixels.
#[derive(Clone, Copy, Debug)]
pub struct WebvgTargets<'a> {
    /// Visibility IDs.
    pub ids: &'a wgpu::TextureView,
    /// Depth, 0 at the near plane.
    pub depth: &'a wgpu::TextureView,
}

/// What one frame draws.
#[derive(Clone, Copy, Debug)]
pub struct WebvgFrame<'a> {
    /// World to clip, column-major, depth 0 at the near plane.
    pub view_proj: [[f32; 4]; 4],
    /// The pack's placement.
    pub instance: WebvgInstance,
    /// The clusters to draw (`WebvgSession::select`).
    pub selection: &'a WebvgSelection,
    /// Target width in pixels.
    pub width: u32,
    /// Target height in pixels.
    pub height: u32,
}

struct PackBuffers {
    capacity: u32,
    cluster_count: u32,
    arena_bytes: u64,
    arena: wgpu::Buffer,
    meshlets: wgpu::Buffer,
    instances: wgpu::Buffer,
    clusters: wgpu::Buffer,
    state: wgpu::Buffer,
    args: wgpu::Buffer,
    sway: wgpu::Buffer,
    bind: wgpu::BindGroup,
    params: wgpu::Buffer,
}

/// The web visibility path's pipelines and the buffers of its open pack.
pub struct WebvgVisibility {
    software: SoftwareRaster,
    bgl: wgpu::BindGroupLayout,
    raster: wgpu::RenderPipeline,
    /// Writes the empty ID on a backend whose clear cannot (ADR-5807).
    fill: Option<wgpu::RenderPipeline>,
    pack: Option<PackBuffers>,
    generation: u64,
}

impl std::fmt::Debug for WebvgVisibility {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebvgVisibility")
            .field("pack_open", &self.pack.is_some())
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

impl WebvgVisibility {
    /// Checks `device` against the path's minimums and, when it meets them, builds the compute
    /// raster (two `atomic<u32>` words per pixel), its merge and the hardware raster.
    ///
    /// # Errors
    ///
    /// [`WebvgVisibilityError::Limits`] before anything is created when the device is below the
    /// minimums; [`WebvgVisibilityError::Render`] when a shader fails to build.
    pub fn new(device: &wgpu::Device) -> Result<Self, WebvgVisibilityError> {
        let report = check_webvg_device(device);
        if !report.limits_ok() {
            return Err(WebvgVisibilityError::Limits(report));
        }
        let d = TrackedDevice::observe(device);
        let mut software = SoftwareRaster::default();
        software.ensure_pipes(&d)?;
        let vertex = wgpu::ShaderStages::VERTEX;
        let bgl = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("webvg raster"),
            entries: &[
                buffer_entry(
                    0,
                    vertex | wgpu::ShaderStages::FRAGMENT,
                    wgpu::BufferBindingType::Uniform,
                ),
                buffer_entry(1, vertex, storage(true)),
                buffer_entry(2, vertex, storage(true)),
                buffer_entry(3, vertex, storage(true)),
                buffer_entry(4, vertex, storage(true)),
                buffer_entry(5, vertex, wgpu::BufferBindingType::Uniform),
            ],
        });
        let layout = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("webvg raster"),
            bind_group_layouts: &[Some(&bgl)],
            immediate_size: 0,
        });
        let raster_module = module(&d, "vis_raster.wgsl", include_str!("../vis_raster.wgsl"))?;
        let raster = d.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("webvg raster"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: &raster_module,
                entry_point: Some("vs_vis"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &raster_module,
                entry_point: Some("fs_vis"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: VIS_FORMAT,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                cull_mode: Some(wgpu::Face::Back),
                ..Default::default()
            },
            // The depth state the compute raster's merge uses, so the two agree per pixel.
            depth_stencil: Some(wgpu::DepthStencilState {
                format: wgpu::TextureFormat::Depth32Float,
                depth_write_enabled: Some(true),
                depth_compare: Some(wgpu::CompareFunction::LessEqual),
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            }),
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: crate::pipeline_cache::cache_for(&d).as_deref(),
        });
        let fill = (!crate::backend_policy::clears_integer_targets_exactly(d.adapter_info().backend))
            .then(|| id_fill_pipeline(&d, &raster_module));
        Ok(Self {
            software,
            bgl,
            raster,
            fill,
            pack: None,
            generation: 0,
        })
    }

    /// `true` while a pack's buffers exist.
    #[must_use]
    pub const fn pack_open(&self) -> bool {
        self.pack.is_some()
    }

    /// Makes the buffers of a pack with `cluster_count` clusters and an arena of `arena_bytes`,
    /// replacing those of the pack open before.
    ///
    /// # Errors
    ///
    /// [`WebvgVisibilityError::Limits`] when the arena or the cluster table is larger than the
    /// device binds as one storage buffer.
    pub fn open_pack(
        &mut self,
        device: &wgpu::Device,
        arena_bytes: u64,
        cluster_count: u32,
    ) -> Result<(), WebvgVisibilityError> {
        let d = TrackedDevice::observe(device);
        let limits = d.limits();
        let capacity = web_cluster_capacity(cluster_count);
        let record = std::mem::size_of::<Meshlet>() as u64;
        let table_bytes = u64::from(cluster_count.max(1)) * record;
        let list_bytes = web_cluster_list_entries(capacity) * 8;
        let largest = arena_bytes.max(table_bytes).max(list_bytes);
        let binding = limits.max_storage_buffer_binding_size;
        if largest > binding || largest > limits.max_buffer_size {
            let (limit, found) = if largest > binding {
                (WebvgLimit::StorageBindingBytes, binding)
            } else {
                (WebvgLimit::BufferBytes, limits.max_buffer_size)
            };
            return Err(WebvgVisibilityError::Limits(WebvgLimitsReport {
                shortfalls: vec![WebvgLimitShortfall {
                    limit,
                    required: largest,
                    found,
                }],
            }));
        }
        let storage_dst = wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST;
        let uniform = wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST;
        let arena = make_buffer(&d, "webvg arena", arena_bytes, storage_dst);
        let meshlets = make_buffer(&d, "webvg clusters", table_bytes, storage_dst);
        let instances = make_buffer(
            &d,
            "webvg instance",
            std::mem::size_of::<GpuInstance>() as u64,
            storage_dst,
        );
        let clusters = make_buffer(&d, "webvg cluster lists", list_bytes, storage_dst);
        let state = make_buffer(
            &d,
            "webvg state",
            WEBVG_STATE_WORDS as u64 * 4,
            storage_dst | wgpu::BufferUsages::COPY_SRC,
        );
        let args = make_buffer(
            &d,
            "webvg indirect",
            32,
            wgpu::BufferUsages::INDIRECT | wgpu::BufferUsages::COPY_DST,
        );
        // No instance of the path sways: the table stays zeroed.
        let sway = make_buffer(&d, "webvg sway", SWAY_TABLE_BYTES, uniform);
        let params = make_buffer(
            &d,
            "webvg raster params",
            std::mem::size_of::<RasterParams>() as u64,
            uniform,
        );
        let bind = d.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("webvg raster"),
            layout: &self.bgl,
            entries: &[
                whole(0, &params),
                whole(1, &instances),
                whole(2, &meshlets),
                whole(3, &arena),
                whole(4, &clusters),
                whole(5, &sway),
            ],
        });
        self.generation += 1;
        self.pack = Some(PackBuffers {
            capacity,
            cluster_count,
            arena_bytes,
            arena,
            meshlets,
            instances,
            clusters,
            state,
            args,
            sway,
            bind,
            params,
        });
        Ok(())
    }

    /// Drops the open pack's buffers.
    pub fn close_pack(&mut self) {
        self.pack = None;
    }

    /// Writes a page a decode turn made resident: its words into the arena and its cluster
    /// records into the cluster table.
    ///
    /// # Errors
    ///
    /// No pack is open, or the page reaches past the open pack's buffers.
    pub fn upload_page(
        &self,
        queue: &wgpu::Queue,
        upload: &WebvgPageUpload,
    ) -> Result<(), WebvgVisibilityError> {
        let pack = self.pack.as_ref().ok_or(WebvgVisibilityError::NoPack)?;
        let words: &[u8] = bytemuck::cast_slice(&upload.words);
        let records: &[u8] = bytemuck::cast_slice(&upload.records);
        let in_arena = upload
            .byte_offset
            .checked_add(words.len() as u64)
            .is_some_and(|end| end <= pack.arena_bytes && upload.byte_offset.is_multiple_of(4));
        let in_table =
            u64::from(upload.cluster_begin) + upload.records.len() as u64 <= u64::from(pack.cluster_count);
        if !in_arena || !in_table {
            return Err(WebvgVisibilityError::PageOutOfRange {
                page_id: upload.page_id,
            });
        }
        let q = TrackedQueue::observe(queue);
        if !words.is_empty() {
            q.write_buffer(&pack.arena, upload.byte_offset, words);
        }
        if !records.is_empty() {
            let offset = u64::from(upload.cluster_begin) * std::mem::size_of::<Meshlet>() as u64;
            q.write_buffer(&pack.meshlets, offset, records);
        }
        Ok(())
    }

    /// Uploads a frame's lists and parameters and returns the lists, which name the cluster
    /// behind each ID the frame writes ([`WebvgDrawList::cluster_of`]).
    ///
    /// # Errors
    ///
    /// No pack is open.
    pub fn prepare(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        frame: &WebvgFrame<'_>,
    ) -> Result<WebvgDrawList, WebvgVisibilityError> {
        let _span = tracing::info_span!("webvg_visibility_prepare").entered();
        let pack = self.pack.as_ref().ok_or(WebvgVisibilityError::NoPack)?;
        let d = TrackedDevice::observe(device);
        let q = TrackedQueue::observe(queue);
        let list = build_draw_list(frame.selection, pack.capacity);
        let instance = GpuInstance {
            model: frame.instance.model,
            sphere: [0.0; 4],
            info: [0; 4],
            scale: [frame.instance.scale, 0.0, 0.0, 0.0],
            shadow: [0.0; 4],
            flags: [0; 4],
        };
        q.write_buffer(&pack.instances, 0, bytemuck::bytes_of(&instance));
        if !list.hardware.is_empty() {
            q.write_buffer(&pack.clusters, 0, bytemuck::cast_slice(&list.hardware));
        }
        if !list.software.is_empty() {
            q.write_buffer(
                &pack.clusters,
                list.software_byte_offset(),
                bytemuck::cast_slice(&list.software),
            );
        }
        q.write_buffer(&pack.state, 0, bytemuck::cast_slice(&list.state));
        let args: WebvgDrawArgs = list.args;
        q.write_buffer(&pack.args, 0, bytemuck::bytes_of(&args));
        let params = RasterParams {
            view_proj: frame.view_proj,
            // Phase 0 of the list: instance `i` of the draw reads list entry `i`.
            info: [pack.capacity, 0, 0, 0],
            mask: [0; 4],
        };
        q.write_buffer(&pack.params, 0, bytemuck::bytes_of(&params));
        self.software.prepare(
            &d,
            &q,
            &SoftwareBindings {
                generation: self.generation,
                instances: &pack.instances,
                meshlets: &pack.meshlets,
                geo: &pack.arena,
                clusters: &pack.clusters,
                state: &pack.state,
                sway: &pack.sway,
            },
            &SoftwareView {
                view_proj: frame.view_proj,
                width: frame.width,
                height: frame.height,
                capacity: pack.capacity,
                cull_back: true,
            },
        )?;
        Ok(list)
    }

    /// Records the frame [`Self::prepare`] uploaded: the hardware clusters into cleared targets,
    /// then the compute raster's clusters merged into the same targets. Records nothing with no
    /// pack open.
    pub fn record(&self, encoder: &mut wgpu::CommandEncoder, targets: &WebvgTargets<'_>) {
        let _span = tracing::info_span!("webvg_visibility").entered();
        let Some(pack) = &self.pack else {
            return;
        };
        {
            let mut pass = encoder.counted_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("webvg raster"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: targets.ids,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: match self.fill {
                            // Zero clears exactly everywhere; the fill below writes the empty ID.
                            Some(_) => wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            None => wgpu::LoadOp::Clear(wgpu::Color {
                                r: f64::from(u32::MAX),
                                g: 0.0,
                                b: 0.0,
                                a: 0.0,
                            }),
                        },
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: targets.depth,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(1.0),
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: None,
                ..Default::default()
            });
            if let Some(fill) = &self.fill {
                pass.counted_set_pipeline(fill);
                pass.counted_draw(0..3, 0..1);
            }
            pass.counted_set_bind_group(0, &pack.bind, &[]);
            pass.counted_set_pipeline(&self.raster);
            pass.counted_draw_indirect(&pack.args, 0);
        }
        self.software.record_clear(encoder);
        self.software.record_round(
            encoder,
            &SoftwareRound {
                state: &pack.state,
                args: &pack.args,
                ids: targets.ids,
                depth: targets.depth,
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::super::software::{
        ARGS_OFFSET, MAX_SOFTWARE_PX, SOFT_ARGS_WORD, SOFT_COUNT_WORD, software_capacity,
    };
    use super::*;
    use crate::visbuffer::webvg_stream::WEBVG_CODE_LIMITS;
    use crate::visbuffer::webvg_web::draw::{WEBVG_STATE_COUNT, WEBVG_STATE_DISPATCH, web_software_capacity};
    use crate::visbuffer::webvg_web::limits::webvg_device_descriptor;
    use crate::visbuffer::webvg_web::select::WEBVG_MAX_SOFTWARE_PX;

    /// The CPU-built state block and lists match what the compute raster reads.
    #[test]
    fn web_draw_constants_match_the_software_raster() {
        assert_eq!(WEBVG_STATE_DISPATCH as u64, SOFT_ARGS_WORD);
        assert_eq!(WEBVG_STATE_COUNT as u64, SOFT_COUNT_WORD);
        assert_eq!(WEBVG_MAX_SOFTWARE_PX, MAX_SOFTWARE_PX as f32);
        // The draw arguments end where the software dispatch starts in the indirect buffer.
        assert_eq!(std::mem::size_of::<WebvgDrawArgs>() as u64, ARGS_OFFSET);
        for capacity in [1, 2, 4096, 0x007f_ffff, 0x00ff_fffe] {
            assert_eq!(web_software_capacity(capacity), software_capacity(capacity));
        }
    }

    /// V1: a device held to `downlevel_webgl2_defaults` reports `webvg_limits` and no
    /// visibility pipeline is created.
    #[test]
    fn a_downlevel_webgl2_device_reports_webvg_limits_and_builds_nothing() {
        let base = crate::device::test_device();
        let descriptor = wgpu::DeviceDescriptor {
            label: Some("webvg downlevel test"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::downlevel_webgl2_defaults()
                .using_resolution(base.adapter.limits()),
            experimental_features: wgpu::ExperimentalFeatures::disabled(),
            memory_hints: wgpu::MemoryHints::MemoryUsage,
            trace: wgpu::Trace::Off,
        };
        let Ok((device, _queue)) = crate::device::request_device_locked(&base.adapter, &descriptor) else {
            eprintln!("skipped: the adapter refused a downlevel device");
            return;
        };
        assert_eq!(device.limits().max_storage_buffers_per_shader_stage, 0);
        let error = WebvgVisibility::new(&device).expect_err("the gate refuses a downlevel device");
        assert_eq!(error.code(), Some(WEBVG_CODE_LIMITS));
        let WebvgVisibilityError::Limits(report) = error else {
            panic!("expected the limits report, got {error}");
        };
        assert!(!report.limits_ok());
        assert!(
            report
                .shortfalls
                .iter()
                .any(|shortfall| shortfall.limit == WebvgLimit::StorageBuffers)
        );
    }

    /// V2: a device at the WebGPU core limits (eight storage buffers, compute, no 64-bit atomic
    /// feature) builds the two-atomic compute raster and the hardware raster.
    #[test]
    fn a_core_limits_device_builds_the_two_atomic_raster() {
        let base = crate::device::test_device();
        let descriptor = webvg_device_descriptor(&base.adapter);
        assert!(descriptor.required_features.is_empty());
        let Ok((device, queue)) = crate::device::request_device_locked(&base.adapter, &descriptor) else {
            eprintln!("skipped: the adapter refused a WebGPU core limits device");
            return;
        };
        if !check_webvg_device(&device).limits_ok() {
            eprintln!("skipped: the adapter is below the WebGPU core limits");
            return;
        }
        assert_eq!(device.limits().max_storage_buffers_per_shader_stage, 8);
        assert!(
            !device
                .features()
                .contains(wgpu::Features::SHADER_INT64_ATOMIC_MIN_MAX)
        );
        assert!(
            !device
                .features()
                .contains(wgpu::Features::SHADER_INT64_ATOMIC_ALL_OPS)
        );
        let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let mut path = WebvgVisibility::new(&device).expect("the core limits device builds the path");
        path.open_pack(&device, 4096, 1).expect("a one-page pack fits");
        let selection = WebvgSelection::default();
        let list = path
            .prepare(
                &device,
                &queue,
                &WebvgFrame {
                    view_proj: regia_core::glam::Mat4::IDENTITY.to_cols_array_2d(),
                    instance: WebvgInstance::default(),
                    selection: &selection,
                    width: 8,
                    height: 8,
                },
            )
            .expect("an open pack prepares");
        assert_eq!(list.args.first_instance, 0);
        let error = regia_core::tasks::block_on(scope.pop());
        assert!(error.is_none(), "validation error: {error:?}");
    }
}
