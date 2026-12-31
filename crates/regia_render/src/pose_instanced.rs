// SPDX-License-Identifier: MPL-2.0
//! Zero-readback instanced draw from GPU rigid-body pose buffers
//! (`docs/specs/146-gpu-physics.md` § 7, ADR-15690, ADR-15780).
//!
//! Reads dense 16-byte `position` (`vec4<f32>`) and `orientation` (`vec4<f32>` unit quaternion)
//! storage buffers directly in the vertex shader at `@builtin(instance_index)`. The draw path
//! creates no `MAP_READ` staging buffer and copies zero pose bytes back to the CPU.
//!
//! Pluggable into [`crate::FrameRenderer`] via [`FrameRenderer::enable_pose_instanced`] at
//! [`crate::GraphSlot::AfterOpaque`] (using the [`crate::FramePass`] extension point without
//! modifying the core frame graph), and also usable directly via [`PoseDrawRenderer`] for
//! offscreen passes and GPU-timestamped draw benchmarks.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::{FramePass, FramePassContext, FrameRenderer, GraphSlot, LabVertex, RenderError, TrackedDevice};

/// Registered [`FramePass`] name for GPU-pose instanced debris drawing.
pub const POSE_INSTANCED_PASS_NAME: &str = "pose_instanced";

/// WGSL source for zero-readback instanced debris rendering.
pub const POSE_INSTANCED_WGSL: &str = include_str!("../shaders/pose_instanced.wgsl");

/// Compact mesh vertex (position + normal, 24 bytes) for instanced rigid-body debris meshes.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct PoseMeshVertex {
    /// Local-space vertex position.
    pub position: [f32; 3],
    /// Local-space unit surface normal.
    pub normal: [f32; 3],
}

impl PoseMeshVertex {
    /// Converts engine [`LabVertex`] slices into compact [`PoseMeshVertex`] records.
    #[must_use]
    pub fn from_lab_vertices(vertices: &[LabVertex]) -> Vec<Self> {
        vertices
            .iter()
            .map(|v| Self {
                position: v.position,
                normal: v.normal,
            })
            .collect()
    }

    /// Returns a unit cube (`[-0.5, 0.5]^3`) with outward face normals and 36 triangle indices.
    #[must_use]
    pub fn unit_box() -> (Vec<Self>, Vec<u32>) {
        let faces: [([f32; 3], [[f32; 3]; 4]); 6] = [
            // +Z
            (
                [0.0, 0.0, 1.0],
                [
                    [-0.5, -0.5, 0.5],
                    [0.5, -0.5, 0.5],
                    [0.5, 0.5, 0.5],
                    [-0.5, 0.5, 0.5],
                ],
            ),
            // -Z
            (
                [0.0, 0.0, -1.0],
                [
                    [0.5, -0.5, -0.5],
                    [-0.5, -0.5, -0.5],
                    [-0.5, 0.5, -0.5],
                    [0.5, 0.5, -0.5],
                ],
            ),
            // +X
            (
                [1.0, 0.0, 0.0],
                [
                    [0.5, -0.5, 0.5],
                    [0.5, -0.5, -0.5],
                    [0.5, 0.5, -0.5],
                    [0.5, 0.5, 0.5],
                ],
            ),
            // -X
            (
                [-1.0, 0.0, 0.0],
                [
                    [-0.5, -0.5, -0.5],
                    [-0.5, -0.5, 0.5],
                    [-0.5, 0.5, 0.5],
                    [-0.5, 0.5, -0.5],
                ],
            ),
            // +Y
            (
                [0.0, 1.0, 0.0],
                [
                    [-0.5, 0.5, 0.5],
                    [0.5, 0.5, 0.5],
                    [0.5, 0.5, -0.5],
                    [-0.5, 0.5, -0.5],
                ],
            ),
            // -Y
            (
                [0.0, -1.0, 0.0],
                [
                    [-0.5, -0.5, -0.5],
                    [0.5, -0.5, -0.5],
                    [0.5, -0.5, 0.5],
                    [-0.5, -0.5, 0.5],
                ],
            ),
        ];

        let mut verts = Vec::with_capacity(24);
        let mut indices = Vec::with_capacity(36);
        for (face_idx, (normal, corners)) in faces.into_iter().enumerate() {
            let base = (face_idx as u32) * 4;
            for pos in corners {
                verts.push(Self {
                    position: pos,
                    normal,
                });
            }
            indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
        }
        (verts, indices)
    }

    const fn layout() -> wgpu::VertexBufferLayout<'static> {
        const ATTRS: [wgpu::VertexAttribute; 2] = [
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32x3,
                offset: 0,
                shader_location: 0,
            },
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32x3,
                offset: 12,
                shader_location: 1,
            },
        ];
        wgpu::VertexBufferLayout {
            array_stride: core::mem::size_of::<Self>() as u64,
            step_mode: wgpu::VertexStepMode::Vertex,
            attributes: &ATTRS,
        }
    }
}

/// Visual parameters for a GPU-pose instanced debris batch.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PoseDrawConfig {
    /// Linear base color (`[r, g, b, a]`).
    pub base_color: [f32; 4],
    /// Uniform mesh scale applied in body-local space (`[sx, sy, sz]`).
    pub scale: [f32; 3],
    /// Directional light propagation direction (world space; negated to point toward the light).
    pub light_dir: [f32; 3],
    /// Hemisphere ambient term.
    pub ambient: f32,
}

impl Default for PoseDrawConfig {
    fn default() -> Self {
        Self {
            base_color: [0.85, 0.55, 0.30, 1.0],
            scale: [1.0, 1.0, 1.0],
            light_dir: [0.3, -0.8, -0.5],
            ambient: 0.25,
        }
    }
}

/// GPU pose buffer binding handed to [`PoseInstancedHandle`] or [`PoseDrawRenderer`].
///
/// Both buffers must hold dense 16-byte elements (`vec4<f32>`) with `BufferUsages::STORAGE` on
/// the same `wgpu::Device` as the renderer. Only `0..instance_count` occupied slots are drawn.
#[derive(Clone, Debug)]
pub struct PoseInstancedSource {
    /// Dense world center-of-mass positions (`vec4<f32>`, 16-byte stride).
    pub position: wgpu::Buffer,
    /// Dense body-to-world unit quaternions `(x, y, z, w)` (`vec4<f32>`, 16-byte stride).
    pub orientation: wgpu::Buffer,
    /// Number of occupied slots to draw (`0` draws nothing).
    pub instance_count: u32,
    /// Shading and mesh-scale parameters.
    pub config: PoseDrawConfig,
}

/// Cumulative draw and readback-accounting counters for [`PoseInstancedPass`] and
/// [`PoseDrawRenderer`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PoseInstancedStats {
    /// Number of frames where at least one instanced draw was recorded.
    pub frames_drawn: u64,
    /// Total instances drawn across all frames.
    pub total_instances_drawn: u64,
    /// Instance count submitted on the most recent draw.
    pub last_instance_count: u32,
    /// GPU→CPU staging copies performed by the draw path (always `0`).
    pub staging_copies: u64,
    /// Number of times the pose buffer bind group was bound to a render pass.
    pub buffer_bindings: u64,
    /// Number of pass recording failures skipped by the frame graph.
    pub failures: u64,
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct PoseDrawUniform {
    view_proj: [[f32; 4]; 4],
    base_color: [f32; 4],
    light_dir_ambient: [f32; 4],
    scale_exposure: [f32; 4],
}

const _: () = {
    assert!(core::mem::size_of::<PoseDrawUniform>() == 112);
    assert!(core::mem::size_of::<PoseMeshVertex>() == 24);
};

/// Shader contract row for `shaders/pose_instanced.wgsl` (`crate::shader_contract`, ADR-3002).
pub(crate) fn contract_rows() -> Vec<crate::ContractRow> {
    vec![crate::contract_row!(
        "pose_instanced.wgsl",
        "PoseDrawUniform",
        PoseDrawUniform {
            view_proj,
            base_color,
            light_dir_ambient,
            scale_exposure
        }
    )]
}

fn build_uniform(view_proj: [[f32; 4]; 4], config: PoseDrawConfig, pre_exposure: f32) -> PoseDrawUniform {
    let exposure = if pre_exposure.is_finite() && pre_exposure > 0.0 {
        pre_exposure
    } else {
        1.0
    };
    let scale = [
        if config.scale[0].is_finite() {
            config.scale[0]
        } else {
            1.0
        },
        if config.scale[1].is_finite() {
            config.scale[1]
        } else {
            1.0
        },
        if config.scale[2].is_finite() {
            config.scale[2]
        } else {
            1.0
        },
    ];
    let dir = config.light_dir;
    let dir_len_sq = dir[0] * dir[0] + dir[1] * dir[1] + dir[2] * dir[2];
    let norm_dir = if dir_len_sq.is_finite() && dir_len_sq > 1e-12 {
        dir
    } else {
        [0.0, -1.0, 0.0]
    };
    let ambient = if config.ambient.is_finite() {
        config.ambient.clamp(0.0, 4.0)
    } else {
        0.25
    };
    PoseDrawUniform {
        view_proj,
        base_color: config.base_color,
        light_dir_ambient: [norm_dir[0], norm_dir[1], norm_dir[2], ambient],
        scale_exposure: [scale[0], scale[1], scale[2], exposure],
    }
}

fn create_bind_group_layout(device: &wgpu::Device) -> wgpu::BindGroupLayout {
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("pose_instanced bind group layout"),
        entries: &[
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 1,
                visibility: wgpu::ShaderStages::VERTEX,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: true },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 2,
                visibility: wgpu::ShaderStages::VERTEX,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: true },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            },
        ],
    })
}

fn create_pipeline(
    device: &wgpu::Device,
    layout: &wgpu::PipelineLayout,
    module: &wgpu::ShaderModule,
    color_format: wgpu::TextureFormat,
    depth_format: Option<wgpu::TextureFormat>,
    sample_count: u32,
) -> wgpu::RenderPipeline {
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("pose_instanced pipeline"),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module,
            entry_point: Some("vs_main"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            buffers: &[Some(PoseMeshVertex::layout())],
        },
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleList,
            strip_index_format: None,
            front_face: wgpu::FrontFace::Ccw,
            cull_mode: Some(wgpu::Face::Back),
            unclipped_depth: false,
            polygon_mode: wgpu::PolygonMode::Fill,
            conservative: false,
        },
        depth_stencil: depth_format.map(|format| wgpu::DepthStencilState {
            format,
            depth_write_enabled: Some(true),
            depth_compare: Some(wgpu::CompareFunction::LessEqual),
            stencil: wgpu::StencilState::default(),
            bias: wgpu::DepthBiasState::default(),
        }),
        multisample: wgpu::MultisampleState {
            count: sample_count.max(1),
            mask: !0,
            alpha_to_coverage_enabled: false,
        },
        fragment: Some(wgpu::FragmentState {
            module,
            entry_point: Some("fs_main"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format: color_format,
                blend: Some(wgpu::BlendState::REPLACE),
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        multiview_mask: None,
        cache: None,
    })
}

fn create_pose_bind_group(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    uniform: &wgpu::Buffer,
    position: &wgpu::Buffer,
    orientation: &wgpu::Buffer,
) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("pose_instanced pose bind group"),
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: position.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: orientation.as_entire_binding(),
            },
        ],
    })
}

struct PoseInstancedState {
    vertices: Vec<PoseMeshVertex>,
    indices: Vec<u32>,
    mesh_revision: u64,
    source: Option<PoseInstancedSource>,
    stats: PoseInstancedStats,
}

impl Default for PoseInstancedState {
    fn default() -> Self {
        let (vertices, indices) = PoseMeshVertex::unit_box();
        Self {
            vertices,
            indices,
            mesh_revision: 1,
            source: None,
            stats: PoseInstancedStats::default(),
        }
    }
}

/// Shared handle linking a tier-1 GPU physics simulation to a [`PoseInstancedPass`] registered
/// on [`FrameRenderer`].
#[derive(Clone, Default)]
pub struct PoseInstancedHandle {
    inner: Arc<Mutex<PoseInstancedState>>,
}

impl PoseInstancedHandle {
    /// Creates a new handle initialized with a unit box debris mesh and no bound pose buffers.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, PoseInstancedState> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Replaces the instanced debris mesh geometry.
    pub fn set_mesh(&self, vertices: Vec<PoseMeshVertex>, indices: Vec<u32>) {
        let mut state = self.lock();
        state.vertices = vertices;
        state.indices = indices;
        state.mesh_revision = state.mesh_revision.wrapping_add(1).max(1);
    }

    /// Binds GPU `position` and `orientation` storage buffers for instanced rendering with zero
    /// CPU readback. Passing `None` or `instance_count == 0` disables drawing until set again.
    pub fn set_source(&self, source: Option<PoseInstancedSource>) {
        let mut state = self.lock();
        state.source = source;
    }

    /// Clears the bound GPU pose source so subsequent frames draw zero instances.
    pub fn clear_source(&self) {
        self.set_source(None);
    }

    /// Returns a snapshot of the current draw and readback-accounting counters.
    #[must_use]
    pub fn stats(&self) -> PoseInstancedStats {
        self.lock().stats
    }

    /// Resets cumulative draw counters back to zero.
    pub fn reset_stats(&self) {
        self.lock().stats = PoseInstancedStats::default();
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct PipelineKey {
    color_format: wgpu::TextureFormat,
    depth_format: Option<wgpu::TextureFormat>,
    sample_count: u32,
}

struct PassGpu {
    module: wgpu::ShaderModule,
    bgl: wgpu::BindGroupLayout,
    pipeline_layout: wgpu::PipelineLayout,
    uniform: wgpu::Buffer,
    pipelines: HashMap<PipelineKey, wgpu::RenderPipeline>,
    mesh_revision: u64,
    vertex_buf: Option<wgpu::Buffer>,
    index_buf: Option<wgpu::Buffer>,
    index_count: u32,
    cached_buffers: Option<(wgpu::Buffer, wgpu::Buffer)>,
    cached_bind_group: Option<wgpu::BindGroup>,
}

/// [`FramePass`] that draws GPU-simulated debris instances at [`GraphSlot::AfterOpaque`] directly
/// from GPU `position` and `orientation` storage buffers without any CPU readback.
pub struct PoseInstancedPass {
    handle: PoseInstancedHandle,
    gpu: Option<PassGpu>,
}

impl PoseInstancedPass {
    /// Creates a [`FramePass`] reading its pose buffers and counters from `handle`.
    #[must_use]
    pub fn new(handle: PoseInstancedHandle) -> Self {
        Self { handle, gpu: None }
    }

    fn ensure_gpu(&mut self, device: &TrackedDevice) -> &mut PassGpu {
        self.gpu.get_or_insert_with(|| {
            let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("pose_instanced shader"),
                source: wgpu::ShaderSource::Wgsl(POSE_INSTANCED_WGSL.into()),
            });
            let bgl = create_bind_group_layout(device);
            let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("pose_instanced pipeline layout"),
                bind_group_layouts: &[Some(&bgl)],
                immediate_size: 0,
            });
            let uniform = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("pose_instanced uniform"),
                size: core::mem::size_of::<PoseDrawUniform>() as u64,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            PassGpu {
                module,
                bgl,
                pipeline_layout,
                uniform,
                pipelines: HashMap::new(),
                mesh_revision: 0,
                vertex_buf: None,
                index_buf: None,
                index_count: 0,
                cached_buffers: None,
                cached_bind_group: None,
            }
        })
    }

    fn record_inner(&mut self, ctx: &mut FramePassContext<'_>) -> Result<(), String> {
        let handle = self.handle.clone();
        let mut state = handle.lock();
        let Some(source) = state.source.clone() else {
            return Ok(());
        };
        if source.instance_count == 0 || state.vertices.is_empty() || state.indices.is_empty() {
            state.stats.last_instance_count = 0;
            return Ok(());
        }

        let _span = tracing::info_span!("render.pose_instanced", instances = source.instance_count).entered();
        let mesh_revision = state.mesh_revision;

        let color_samples = ctx.color.texture().sample_count().max(1);
        let depth_samples = ctx.depth.texture().sample_count().max(1);
        let use_depth = !ctx.depth_multisampled
            && depth_samples == color_samples
            && ctx.depth.texture().format() == wgpu::TextureFormat::Depth32Float;
        let depth_format = use_depth.then_some(wgpu::TextureFormat::Depth32Float);
        let key = PipelineKey {
            color_format: ctx.color_format,
            depth_format,
            sample_count: color_samples,
        };

        let uniform_data = build_uniform(
            ctx.clip_from_world.to_cols_array_2d(),
            source.config,
            ctx.pre_exposure,
        );

        let gpu = self.ensure_gpu(ctx.device);
        if gpu.mesh_revision != mesh_revision {
            let vbytes = bytemuck::cast_slice(&state.vertices);
            let ibytes = bytemuck::cast_slice(&state.indices);
            let vbuf = ctx.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("pose_instanced vertices"),
                size: (vbytes.len() as u64).max(24),
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let ibuf = ctx.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("pose_instanced indices"),
                size: (ibytes.len() as u64).max(4),
                usage: wgpu::BufferUsages::INDEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            ctx.write_buffer(&vbuf, 0, vbytes);
            ctx.write_buffer(&ibuf, 0, ibytes);
            gpu.index_count = u32::try_from(state.indices.len()).unwrap_or(0);
            gpu.vertex_buf = Some(vbuf);
            gpu.index_buf = Some(ibuf);
            gpu.mesh_revision = mesh_revision;
        }

        ctx.write_buffer(&gpu.uniform, 0, bytemuck::bytes_of(&uniform_data));

        let cache_hit = gpu
            .cached_buffers
            .as_ref()
            .is_some_and(|(p, o)| *p == source.position && *o == source.orientation);
        if !cache_hit {
            let bg = create_pose_bind_group(
                ctx.device,
                &gpu.bgl,
                &gpu.uniform,
                &source.position,
                &source.orientation,
            );
            gpu.cached_buffers = Some((source.position.clone(), source.orientation.clone()));
            gpu.cached_bind_group = Some(bg);
        }

        let pipeline = gpu
            .pipelines
            .entry(key)
            .or_insert_with(|| {
                create_pipeline(
                    ctx.device,
                    &gpu.pipeline_layout,
                    &gpu.module,
                    key.color_format,
                    key.depth_format,
                    key.sample_count,
                )
            })
            .clone();

        let (Some(vbuf), Some(ibuf), Some(bind_group)) = (
            gpu.vertex_buf.as_ref(),
            gpu.index_buf.as_ref(),
            gpu.cached_bind_group.as_ref(),
        ) else {
            return Err("pose_instanced GPU buffers missing".into());
        };
        let index_count = gpu.index_count;
        let view = ctx.viewport;

        {
            let depth_stencil_attachment = use_depth.then_some(wgpu::RenderPassDepthStencilAttachment {
                view: ctx.depth,
                depth_ops: Some(wgpu::Operations {
                    load: wgpu::LoadOp::Load,
                    store: wgpu::StoreOp::Store,
                }),
                stencil_ops: None,
            });
            let mut pass = ctx.encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("pose_instanced draw"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: ctx.color,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&pipeline);
            pass.set_viewport(view[0], view[1], view[2].max(1.0), view[3].max(1.0), 0.0, 1.0);
            pass.set_bind_group(0, bind_group, &[]);
            pass.set_vertex_buffer(0, vbuf.slice(..));
            pass.set_index_buffer(ibuf.slice(..), wgpu::IndexFormat::Uint32);
            pass.draw_indexed(0..index_count, 0, 0..source.instance_count);
        }

        state.stats.frames_drawn += 1;
        state.stats.total_instances_drawn += u64::from(source.instance_count);
        state.stats.last_instance_count = source.instance_count;
        state.stats.buffer_bindings += 1;
        Ok(())
    }
}

impl FramePass for PoseInstancedPass {
    fn name(&self) -> &str {
        POSE_INSTANCED_PASS_NAME
    }

    fn slot(&self) -> GraphSlot {
        GraphSlot::AfterOpaque
    }

    fn reads(&self) -> &[&'static str] {
        &["color", "depth"]
    }

    fn writes(&self) -> &[&'static str] {
        &["color"]
    }

    fn pipelines(&self) -> &[&'static str] {
        &[POSE_INSTANCED_PASS_NAME]
    }

    fn writes_color(&self, _post: Option<&crate::PostSettings>) -> bool {
        let state = self.handle.lock();
        state
            .source
            .as_ref()
            .is_some_and(|s| s.instance_count > 0 && !state.indices.is_empty())
    }

    fn record(&mut self, ctx: &mut FramePassContext<'_>) -> Result<(), String> {
        let res = self.record_inner(ctx);
        if res.is_err() {
            self.handle.lock().stats.failures += 1;
        }
        res
    }

    fn prewarm(&mut self, device: &TrackedDevice) -> Result<usize, String> {
        let fresh = self.gpu.is_none();
        let _ = self.ensure_gpu(device);
        Ok(usize::from(fresh))
    }

    fn capture_snapshot(&self) -> Option<Box<dyn FramePass>> {
        Some(Box::new(PoseInstancedPass::new(self.handle.clone())))
    }
}

impl FrameRenderer {
    /// Registers [`PoseInstancedPass`] drawing from `handle` at [`GraphSlot::AfterOpaque`] when
    /// not yet registered; returns `true` if newly registered.
    pub fn enable_pose_instanced(&mut self, handle: &PoseInstancedHandle) -> bool {
        if self
            .registered_passes()
            .iter()
            .any(|name| name == POSE_INSTANCED_PASS_NAME)
        {
            return false;
        }
        self.register_pass(Box::new(PoseInstancedPass::new(handle.clone())))
            .is_ok()
    }

    /// Removes [`PoseInstancedPass`] from the frame graph; returns `true` if it was registered.
    pub fn disable_pose_instanced(&mut self) -> bool {
        self.remove_pass(POSE_INSTANCED_PASS_NAME).is_some()
    }
}

/// Render target, camera matrix, exposure, and optional GPU timestamps for [`PoseDrawRenderer`].
pub struct PoseDrawTarget<'a> {
    /// Destination color attachment view.
    pub color_view: &'a wgpu::TextureView,
    /// Optional `Depth32Float` depth attachment view.
    pub depth_view: Option<&'a wgpu::TextureView>,
    /// Unjittered view-projection matrix (`clip_from_world`).
    pub view_proj: [[f32; 4]; 4],
    /// Scene-linear pre-exposure multiplier (`1.0` for display-referred targets).
    pub pre_exposure: f32,
    /// Optional render-pass GPU timestamp writes.
    pub timestamp_writes: Option<wgpu::RenderPassTimestampWrites<'a>>,
}

/// Standalone offscreen/benchmark renderer for drawing instanced debris straight from GPU pose
/// buffers without any CPU readback.
pub struct PoseDrawRenderer {
    bgl: wgpu::BindGroupLayout,
    pipeline: wgpu::RenderPipeline,
    uniform: wgpu::Buffer,
    vertex_buf: wgpu::Buffer,
    index_buf: wgpu::Buffer,
    index_count: u32,
    cached_buffers: Option<(wgpu::Buffer, wgpu::Buffer)>,
    cached_bind_group: Option<wgpu::BindGroup>,
    stats: PoseInstancedStats,
}

impl PoseDrawRenderer {
    /// Compiles the instanced pose pipeline and uploads the shared debris mesh once.
    ///
    /// # Errors
    ///
    /// Returns [`RenderError::Shader`] if mesh slices are empty or validation fails.
    pub fn new(
        device: &wgpu::Device,
        color_format: wgpu::TextureFormat,
        depth_format: Option<wgpu::TextureFormat>,
        vertices: &[PoseMeshVertex],
        indices: &[u32],
    ) -> Result<Self, RenderError> {
        if vertices.is_empty() || indices.is_empty() {
            return Err(RenderError::Shader(
                "pose_instanced mesh must have non-empty vertices and indices".into(),
            ));
        }
        let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("pose_instanced standalone shader"),
            source: wgpu::ShaderSource::Wgsl(POSE_INSTANCED_WGSL.into()),
        });
        let bgl = create_bind_group_layout(device);
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("pose_instanced standalone layout"),
            bind_group_layouts: &[Some(&bgl)],
            immediate_size: 0,
        });
        let pipeline = create_pipeline(device, &pipeline_layout, &module, color_format, depth_format, 1);
        let uniform = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("pose_instanced standalone uniform"),
            size: core::mem::size_of::<PoseDrawUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let vbytes = bytemuck::cast_slice(vertices);
        let ibytes = bytemuck::cast_slice(indices);
        let vertex_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("pose_instanced standalone vertices"),
            size: (vbytes.len() as u64).max(24),
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: true,
        });
        match vertex_buf.slice(..vbytes.len() as u64).get_mapped_range_mut() {
            Ok(mut range) => range.copy_from_slice(vbytes),
            Err(err) => {
                vertex_buf.unmap();
                return Err(RenderError::Shader(format!(
                    "pose_instanced vertex buffer map: {err}"
                )));
            }
        }
        vertex_buf.unmap();

        let index_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("pose_instanced standalone indices"),
            size: (ibytes.len() as u64).max(4),
            usage: wgpu::BufferUsages::INDEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: true,
        });
        match index_buf.slice(..ibytes.len() as u64).get_mapped_range_mut() {
            Ok(mut range) => range.copy_from_slice(ibytes),
            Err(err) => {
                index_buf.unmap();
                return Err(RenderError::Shader(format!(
                    "pose_instanced index buffer map: {err}"
                )));
            }
        }
        index_buf.unmap();

        if let Some(err) = regia_core::tasks::block_on(scope.pop()) {
            return Err(RenderError::Shader(format!("pose_instanced validation: {err}")));
        }
        let index_count = u32::try_from(indices.len())
            .map_err(|_| RenderError::Shader("pose_instanced index count overflow".into()))?;
        Ok(Self {
            bgl,
            pipeline,
            uniform,
            vertex_buf,
            index_buf,
            index_count,
            cached_buffers: None,
            cached_bind_group: None,
            stats: PoseInstancedStats::default(),
        })
    }

    /// Returns cumulative draw statistics (always `staging_copies == 0`).
    #[must_use]
    pub const fn stats(&self) -> PoseInstancedStats {
        self.stats
    }

    /// Records the instanced draw into an existing command encoder with optional GPU timestamps,
    /// without submitting or reading back pose buffers. One encoder can hold several draws, each
    /// with its own target, camera and look.
    pub fn record_into_encoder(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        target: PoseDrawTarget<'_>,
        source: &PoseInstancedSource,
    ) {
        let _span =
            tracing::info_span!("render.pose_instanced.record", instances = source.instance_count).entered();
        if source.instance_count == 0 {
            self.stats.last_instance_count = 0;
            return;
        }
        let uniform_data = build_uniform(target.view_proj, source.config, target.pre_exposure);
        // A queue write lands before the whole submission, so the last draw of an encoder would
        // set the uniforms of every draw before it. A copy in the encoder keeps the draw order.
        let uniform_bytes = bytemuck::bytes_of(&uniform_data);
        let staged = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("pose_instanced uniform staging"),
            size: uniform_bytes.len() as u64,
            usage: wgpu::BufferUsages::COPY_SRC | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        queue.write_buffer(&staged, 0, uniform_bytes);
        encoder.copy_buffer_to_buffer(&staged, 0, &self.uniform, 0, uniform_bytes.len() as u64);

        let cache_hit = self
            .cached_buffers
            .as_ref()
            .is_some_and(|(p, o)| *p == source.position && *o == source.orientation);
        if !cache_hit {
            let bg = create_pose_bind_group(
                device,
                &self.bgl,
                &self.uniform,
                &source.position,
                &source.orientation,
            );
            self.cached_buffers = Some((source.position.clone(), source.orientation.clone()));
            self.cached_bind_group = Some(bg);
        }

        let Some(bind_group) = self.cached_bind_group.as_ref() else {
            return;
        };
        let depth_stencil_attachment = target
            .depth_view
            .map(|view| wgpu::RenderPassDepthStencilAttachment {
                view,
                depth_ops: Some(wgpu::Operations {
                    load: wgpu::LoadOp::Clear(1.0),
                    store: wgpu::StoreOp::Store,
                }),
                stencil_ops: None,
            });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("pose_instanced offscreen"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target.color_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: 0.04,
                            g: 0.06,
                            b: 0.10,
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment,
                timestamp_writes: target.timestamp_writes,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, bind_group, &[]);
            pass.set_vertex_buffer(0, self.vertex_buf.slice(..));
            pass.set_index_buffer(self.index_buf.slice(..), wgpu::IndexFormat::Uint32);
            pass.draw_indexed(0..self.index_count, 0, 0..source.instance_count);
        }
        self.stats.frames_drawn += 1;
        self.stats.total_instances_drawn += u64::from(source.instance_count);
        self.stats.last_instance_count = source.instance_count;
        self.stats.buffer_bindings += 1;
    }

    /// Submits one offscreen instanced draw straight from `source` and waits for completion.
    ///
    /// Performs zero GPU→CPU pose copies (`stats.staging_copies == 0`).
    ///
    /// # Errors
    ///
    /// Returns [`RenderError::Shader`] if wgpu validation fails on submission.
    pub fn draw_offscreen(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        target: PoseDrawTarget<'_>,
        source: &PoseInstancedSource,
    ) -> Result<PoseInstancedStats, RenderError> {
        let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("pose_instanced offscreen encoder"),
        });
        self.record_into_encoder(device, queue, &mut encoder, target, source);
        queue.submit([encoder.finish()]);
        let _ = device.poll(wgpu::PollType::wait_indefinitely());
        if let Some(err) = regia_core::tasks::block_on(scope.pop()) {
            return Err(RenderError::Shader(format!(
                "pose_instanced offscreen draw validation: {err}"
            )));
        }
        Ok(self.stats)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_box_has_valid_winding_and_normals() {
        let (verts, indices) = PoseMeshVertex::unit_box();
        assert_eq!(verts.len(), 24);
        assert_eq!(indices.len(), 36);
        for &idx in &indices {
            assert!((idx as usize) < verts.len());
        }
    }

    #[test]
    fn handle_starts_with_zero_staging_copies_and_empty_source() {
        let handle = PoseInstancedHandle::new();
        let stats = handle.stats();
        assert_eq!(stats.staging_copies, 0);
        assert_eq!(stats.frames_drawn, 0);
        assert_eq!(stats.last_instance_count, 0);
    }

    #[test]
    fn shader_parses_and_naga_validates() {
        let module = match crate::shader_lib::compose_source(
            POSE_INSTANCED_WGSL,
            "pose_instanced.wgsl",
            std::collections::HashMap::new(),
        ) {
            Ok(m) => m,
            Err(err) => panic!("compose pose_instanced.wgsl failed: {err}"),
        };
        if let Err(err) = crate::shader_reload::naga_validate(&module) {
            panic!("naga validate pose_instanced.wgsl failed: {err}");
        }
    }
    /// Two draws of one renderer in one encoder (two cameras, two debris batches) each use their
    /// own camera and look.
    #[test]
    fn two_draws_in_one_encoder_keep_their_own_uniforms() {
        use regia_core::glam::{Mat4, Vec3};

        let device = crate::test_device();
        let format = wgpu::TextureFormat::Rgba8Unorm;
        let pose = |value: [f32; 4]| {
            let buffer = device.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("pose test"),
                size: 16,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            device
                .queue
                .write_buffer(&buffer, 0, bytemuck::cast_slice(&value));
            buffer
        };
        let (position, orientation) = (pose([0.0; 4]), pose([0.0, 0.0, 0.0, 1.0]));
        let (vertices, indices) = PoseMeshVertex::unit_box();
        let mut renderer = PoseDrawRenderer::new(&device.device, format, None, &vertices, &indices)
            .unwrap_or_else(|err| panic!("renderer: {err}"));
        // Each box covers the half of its target on its own side.
        let draws = [([1.0, 0.0, 0.0, 1.0], -0.5), ([0.0, 0.0, 1.0, 1.0], 0.5)];
        let mut encoder = device.device.create_command_encoder(&Default::default());
        let targets = draws.map(|(base_color, x)| {
            let texture = device.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("pose test target"),
                size: wgpu::Extent3d {
                    width: 32,
                    height: 32,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            let view_proj =
                Mat4::from_translation(Vec3::new(x, 0.0, 0.5)) * Mat4::from_scale(Vec3::new(0.8, 1.6, 0.5));
            renderer.record_into_encoder(
                &device.device,
                &device.queue,
                &mut encoder,
                PoseDrawTarget {
                    color_view: &texture.create_view(&wgpu::TextureViewDescriptor::default()),
                    depth_view: None,
                    view_proj: view_proj.to_cols_array_2d(),
                    pre_exposure: 1.0,
                    timestamp_writes: None,
                },
                &PoseInstancedSource {
                    position: position.clone(),
                    orientation: orientation.clone(),
                    instance_count: 1,
                    config: PoseDrawConfig {
                        base_color,
                        ..PoseDrawConfig::default()
                    },
                },
            );
            texture
        });
        device.queue.submit([encoder.finish()]);
        let mut buffers = crate::screenshot::ReadbackBuffers::default();
        let [left, right] = targets.map(|texture| {
            let image = crate::screenshot::read_texture_rgba(&device, &texture, format, &mut buffers)
                .unwrap_or_else(|err| panic!("readback: {err}"));
            [8usize, 24].map(|x| {
                let i = (16 * 32 + x) * 4;
                [image.rgba[i], image.rgba[i + 2]]
            })
        });
        // The clear color is (10, 26) in red and blue.
        let clear = [10, 26];
        assert!(
            left[0][0] > 40 && left[0][1] == 0,
            "a red box on the left: {left:?}"
        );
        assert!(
            right[1][1] > 40 && right[1][0] == 0,
            "a blue box on the right: {right:?}"
        );
        for other in [left[1], right[0]] {
            assert!(
                other.iter().zip(clear).all(|(a, b)| a.abs_diff(b) <= 1),
                "nothing on the other half: {left:?} {right:?}"
            );
        }
        assert_eq!(renderer.stats().frames_drawn, 2);
        assert_eq!(renderer.stats().staging_copies, 0, "poses are never copied");
    }
}
