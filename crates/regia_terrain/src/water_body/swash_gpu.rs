// SPDX-License-Identifier: MIT
// Ported from Swash (https://github.com/Zicore/swash, commit 339d120, MIT),
// src/sim/Water.ts and src/sim/water.wgsl.
// Copyright (c) 2026 Zicore.
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without restriction,
// including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so,
// subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or substantial
// portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT
// LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN
// NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY,
// WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
// SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
//! GPU compute pass and renderer for the shallow-water swash solver (ADR-16505).
//!
//! Runs B1 (`cs_prepare`, `cs_momentum`, `cs_continuity`) and B2 (`cs_surf_compose`,
//! `cs_surf_slope`, `cs_surf_foam`, `cs_surf_drift_wet`) in storage buffers with 256-byte
//! aligned row strides, then copies the outputs into 2D textures (`Rgba32Float` for surface,
//! slope, foam, drift, and state; `Rg32Float` for the exported [`SwashWetnessMask`]) so the
//! shoreline render shader and wet-sand consumers run across all four target platforms without
//! requiring optional float-texture filterability.

use std::collections::HashMap;
use std::time::Instant;

use bytemuck::{Pod, Zeroable};
use regia_render::{RenderDevice, RenderError};
use serde::Serialize;

use super::swash::{
    SWASH_DRIFT_PERIOD, SWASH_DRY, SWASH_FADE_IN_SECONDS, SWASH_FLOW_COURANT_DEEP, SWASH_MAX_SUBSTEPS,
    SWASH_WETNESS_THRESHOLD, SwashBedSource, SwashConfig, SwashError, SwashStats, SwashWetnessMask,
    smootherstep,
};

/// Compute pass label in frame graph and GPU profiles.
pub const SWASH_PASS_NAME: &str = "water_swash";

/// WGSL compute shader for B1 shallow-water solver and B2 surf pass (`water_swash.wgsl`).
pub const SWASH_SHADER: &str = include_str!("water_swash.wgsl");

/// WGSL render shader for the shoreline swash sheet and surf foam (`water_swash_draw.wgsl`).
pub const SWASH_DRAW_SHADER: &str = include_str!("water_swash_draw.wgsl");

/// Compute workgroup edge length in `water_swash.wgsl`.
const WORKGROUP: u32 = 8;

/// Uniform slots allocated per frame: 1 prepare + `SWASH_MAX_SUBSTEPS` substeps + 1 surf pass.
const UNIFORM_SLOTS: usize = SWASH_MAX_SUBSTEPS as usize + 2;

/// Uniform layout mirroring `SwashParams` in `water_swash.wgsl`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
struct SwashParamsUniform {
    grid: [u32; 4],
    flags: [u32; 4],
    timing: [f32; 4],
    world: [f32; 4],
    phys: [f32; 4],
    surf: [f32; 4],
    wave: [f32; 4],
    orient: [f32; 4],
    shift_seed: [i32; 4],
}

/// Uniform layout mirroring `SwashDrawParams` in `water_swash_draw.wgsl`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct SwashDrawUniform {
    /// Camera view-projection matrix in column-major order.
    pub view_proj: [[f32; 4]; 4],
    /// Inverse view-projection matrix in column-major order.
    pub inv_view_proj: [[f32; 4]; 4],
    /// Camera eye position (`xyz`) and simulation time (`w`).
    pub eye: [f32; 4],
    /// Unit vector toward sun (`xyz`) and sun illuminance times `out_scale` (`w`).
    pub sun_dir: [f32; 4],
    /// Sun linear color (`rgb`) and ambient sky illuminance times `out_scale` (`w`).
    pub sun_color: [f32; 4],
    /// Sky zenith radiance times `out_scale` (`rgb`) and `out_scale` (`w`).
    pub sky_zenith: [f32; 4],
    /// Sky horizon radiance times `out_scale` (`rgb`) and display mode (`w`: 0 HDR, 1 linear, 2 sRGB).
    pub sky_horizon: [f32; 4],
    /// Strip origin (`xy`), cell size (`z`), and dual-phase drift blend weight B (`w`).
    pub strip: [f32; 4],
    /// Grid dimensions `[nx, nz]` (`xy`), mesh vertex stride (`z`), and sea level (`w`).
    pub grid: [f32; 4],
    /// Strip orientation `[cos_yaw, sin_yaw, half_cell_m, fade_in]` (ADR-16528).
    pub orient: [f32; 4],
    /// Effective four-edge fade margins `[m_neg_x, m_pos_x, m_neg_z, m_pos_z]` in meters.
    pub margins: [f32; 4],
    /// Water Beer-Lambert absorption (`rgb`) and scattering (`w`).
    pub absorption: [f32; 4],
    /// Water scatter color (`rgb`) and wet-sand darkening strength (`w`).
    pub scatter: [f32; 4],
    /// Water surface `[normal_strength, ripple_scale, refraction, roughness]`.
    pub surface: [f32; 4],
    /// Viewport `[width, height, 1/width, 1/height]`.
    pub screen: [f32; 4],
    /// Projection `[near, far, tan(fov_y / 2), composite (1 if scene_tex bound)]`.
    pub depth_mode: [f32; 4],
    /// Ripple flow-map phases `[phase_a, phase_b, weight_a, cycle_secs]`.
    pub flow: [f32; 4],
    /// Ripple scroll offsets `[scroll_ax, scroll_ay, scroll_bx, scroll_by]`.
    pub scroll: [f32; 4],
    /// Optical parameters `[glint_strength, body_foam, 0, 0]`.
    pub optics: [f32; 4],
    /// World area `[min_x, min_z, max_x, max_z]` that another surface owns; empty when its minimum is not below
    /// its maximum.
    pub owned: [f32; 4],
}

/// GPU readback of a [`SwashGpu`] simulation for verification and telemetry.
#[derive(Debug, Clone, PartialEq)]
pub struct SwashReadback {
    /// Grid dimensions `[nx, nz]`.
    pub grid_size: [u32; 2],
    /// Shallow-water state `[h, u, v, bed]`, row-major (`x` fastest).
    pub state: Vec<[f32; 4]>,
    /// Reconstructed surface `[level, depth, roller_intensity, bore_speed]`.
    pub surface: Vec<[f32; 4]>,
    /// Surf foam `[density, bubbles, suspended_sand, max_climb_height]`.
    pub foam: Vec<[f32; 4]>,
    /// Wetness mask `[wetness_01, last_wet_time_s]`.
    pub wetness: Vec<[f32; 2]>,
}

/// Measured GPU cost of stepping a swash shore strip ([`SwashGpu::measure_cost`]).
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct SwashCost {
    /// Grid dimensions `[nx, nz]`.
    pub grid_size: [u32; 2],
    /// Strip physical size `[length_x, width_z]` (m).
    pub strip_size: [f32; 2],
    /// Cell spacing `dx` (m).
    pub cell_size: f32,
    /// Number of timed frames.
    pub frames: u32,
    /// Shallow-water substeps executed per frame.
    pub substeps_per_frame: u32,
    /// Total GPU buffer and texture memory allocated by the strip (bytes).
    pub gpu_bytes: u64,
    /// Median GPU compute pass duration by timestamp queries (ms; `None` if unsupported).
    pub compute_ms: Option<f64>,
    /// Median GPU buffer-to-texture copy duration by timestamp queries (ms; `None` if unsupported).
    pub copy_ms: Option<f64>,
    /// Median wall time from submit to completion for one step (ms).
    pub submit_ms: f64,
}

struct ComputePipelines {
    uniform_layout: wgpu::BindGroupLayout,
    prepare_layout: wgpu::BindGroupLayout,
    pair_layout: wgpu::BindGroupLayout,
    foam_layout: wgpu::BindGroupLayout,
    drift_wet_layout: wgpu::BindGroupLayout,
    recenter_wet_layout: wgpu::BindGroupLayout,
    prepare: wgpu::ComputePipeline,
    recenter_vec4: wgpu::ComputePipeline,
    recenter_wet: wgpu::ComputePipeline,
    momentum: wgpu::ComputePipeline,
    continuity: wgpu::ComputePipeline,
    surf_compose: wgpu::ComputePipeline,
    surf_slope: wgpu::ComputePipeline,
    surf_foam: wgpu::ComputePipeline,
    surf_drift_wet: wgpu::ComputePipeline,
}

impl ComputePipelines {
    fn new(device: &wgpu::Device) -> Result<Self, RenderError> {
        let storage = |binding: u32, read_only: bool| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Storage { read_only },
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        };

        let uniform_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("swash uniform layout"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: true,
                    min_binding_size: wgpu::BufferSize::new(size_of::<SwashParamsUniform>() as u64),
                },
                count: None,
            }],
        });

        let prepare_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("swash prepare layout"),
            entries: &[storage(0, true), storage(3, false), storage(5, true)],
        });
        let pair_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("swash pair layout"),
            entries: &[storage(0, true), storage(3, false)],
        });
        let foam_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("swash foam layout"),
            entries: &[
                storage(0, true),
                storage(1, true),
                storage(2, true),
                storage(3, false),
            ],
        });
        let drift_wet_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("swash drift wet layout"),
            entries: &[
                storage(0, true),
                storage(2, true),
                storage(3, false),
                storage(4, false),
            ],
        });
        let recenter_wet_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("swash recenter wet layout"),
            entries: &[storage(0, true), storage(4, false), storage(6, true)],
        });

        let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("water_swash.wgsl"),
            source: regia_render::wgsl_source(SWASH_SHADER),
        });

        let make_pipeline = |label: &str, group1: &wgpu::BindGroupLayout, entry: &str| {
            let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some(label),
                bind_group_layouts: &[Some(&uniform_layout), Some(group1)],
                immediate_size: 0,
            });
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(label),
                layout: Some(&layout),
                module: &module,
                entry_point: Some(entry),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                cache: None,
            })
        };

        let prepare = make_pipeline("swash cs_prepare", &prepare_layout, "cs_prepare");
        let recenter_vec4 = make_pipeline("swash cs_recenter_vec4", &pair_layout, "cs_recenter_vec4");
        let recenter_wet = make_pipeline("swash cs_recenter_wet", &recenter_wet_layout, "cs_recenter_wet");
        let momentum = make_pipeline("swash cs_momentum", &pair_layout, "cs_momentum");
        let continuity = make_pipeline("swash cs_continuity", &pair_layout, "cs_continuity");
        let surf_compose = make_pipeline("swash cs_surf_compose", &pair_layout, "cs_surf_compose");
        let surf_slope = make_pipeline("swash cs_surf_slope", &pair_layout, "cs_surf_slope");
        let surf_foam = make_pipeline("swash cs_surf_foam", &foam_layout, "cs_surf_foam");
        let surf_drift_wet = make_pipeline("swash cs_surf_drift_wet", &drift_wet_layout, "cs_surf_drift_wet");

        if let Some(err) = regia_core::tasks::block_on(scope.pop()) {
            return Err(RenderError::Shader(format!("water_swash.wgsl: {err}")));
        }
        Ok(Self {
            uniform_layout,
            prepare_layout,
            pair_layout,
            foam_layout,
            drift_wet_layout,
            recenter_wet_layout,
            prepare,
            recenter_vec4,
            recenter_wet,
            momentum,
            continuity,
            surf_compose,
            surf_slope,
            surf_foam,
            surf_drift_wet,
        })
    }
}

struct DrawResources {
    bind_layout: wgpu::BindGroupLayout,
    scene_layout: wgpu::BindGroupLayout,
    pipeline_layout: wgpu::PipelineLayout,
    module: wgpu::ShaderModule,
    uniform_buffer: wgpu::Buffer,
    pipelines: HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>,
}

impl DrawResources {
    fn new(device: &wgpu::Device) -> Result<Self, RenderError> {
        let tex_entry = |binding: u32| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: false },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let bind_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("swash draw layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: wgpu::BufferSize::new(size_of::<SwashDrawUniform>() as u64),
                    },
                    count: None,
                },
                tex_entry(1),
                tex_entry(2),
                tex_entry(3),
                tex_entry(4),
                tex_entry(5),
                tex_entry(6),
            ],
        });
        let scene_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("swash draw scene layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Depth,
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("swash draw pipeline layout"),
            bind_group_layouts: &[Some(&bind_layout), Some(&scene_layout)],
            immediate_size: 0,
        });
        let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("water_swash_draw.wgsl"),
            source: regia_render::wgsl_source(SWASH_DRAW_SHADER),
        });
        if let Some(err) = regia_core::tasks::block_on(scope.pop()) {
            return Err(RenderError::Shader(format!("water_swash_draw.wgsl: {err}")));
        }
        let uniform_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("swash draw uniform"),
            size: size_of::<SwashDrawUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Ok(Self {
            bind_layout,
            scene_layout,
            pipeline_layout,
            module,
            uniform_buffer,
            pipelines: HashMap::new(),
        })
    }

    fn create_scene_group(
        &self,
        device: &wgpu::Device,
        scene_view: &wgpu::TextureView,
        depth_view: &wgpu::TextureView,
        ripple_view: &wgpu::TextureView,
        ripple_sampler: &wgpu::Sampler,
        clamp_sampler: &wgpu::Sampler,
    ) -> wgpu::BindGroup {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("swash draw scene group"),
            layout: &self.scene_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(scene_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(depth_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(ripple_view),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::Sampler(ripple_sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: wgpu::BindingResource::Sampler(clamp_sampler),
                },
            ],
        })
    }

    fn pipeline(&mut self, device: &wgpu::Device, format: wgpu::TextureFormat) -> &wgpu::RenderPipeline {
        let premult = wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::One,
            dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
            operation: wgpu::BlendOperation::Add,
        };
        self.pipelines.entry(format).or_insert_with(|| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("swash draw pipeline"),
                layout: Some(&self.pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &self.module,
                    entry_point: Some("vs_swash"),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    buffers: &[],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &self.module,
                    entry_point: Some("fs_swash"),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: Some(wgpu::BlendState {
                            color: premult,
                            alpha: premult,
                        }),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                primitive: wgpu::PrimitiveState {
                    topology: wgpu::PrimitiveTopology::TriangleList,
                    cull_mode: None,
                    ..Default::default()
                },
                depth_stencil: Some(wgpu::DepthStencilState {
                    format: wgpu::TextureFormat::Depth32Float,
                    depth_write_enabled: Some(false),
                    depth_compare: Some(wgpu::CompareFunction::LessEqual),
                    stencil: wgpu::StencilState::default(),
                    bias: wgpu::DepthBiasState {
                        constant: -2,
                        slope_scale: -1.0,
                        clamp: 0.0,
                    },
                }),
                multisample: wgpu::MultisampleState::default(),
                multiview_mask: None,
                cache: None,
            })
        })
    }
}

struct StripBuffers {
    nx: u32,
    nz: u32,
    stride4: u32,
    stride2: u32,
    gpu_bytes: u64,
    uniform_stride: u32,
    uniform_buf: wgpu::Buffer,
    uniform_group: wgpu::BindGroup,
    state: [wgpu::Buffer; 2],
    state_parity: usize,
    bed_buf: wgpu::Buffer,
    surf_buf: wgpu::Buffer,
    slope_buf: wgpu::Buffer,
    foam: [wgpu::Buffer; 2],
    foam_parity: usize,
    drift: [wgpu::Buffer; 2],
    drift_parity: usize,
    wet_buf: wgpu::Buffer,
    surf_tex: wgpu::Texture,
    slope_tex: wgpu::Texture,
    foam_tex: wgpu::Texture,
    drift_tex: wgpu::Texture,
    wet_tex: wgpu::Texture,
    wet_view: wgpu::TextureView,
    state_tex: wgpu::Texture,
    draw_group: Option<wgpu::BindGroup>,
    prepare_groups: [wgpu::BindGroup; 2],
    state_pair_groups: [wgpu::BindGroup; 2],
    compose_groups: [wgpu::BindGroup; 2],
    slope_group: wgpu::BindGroup,
    foam_groups: [[wgpu::BindGroup; 2]; 2],
    drift_wet_groups: [[wgpu::BindGroup; 2]; 2],
    foam_pair_groups: [wgpu::BindGroup; 2],
    drift_pair_groups: [wgpu::BindGroup; 2],
}

impl StripBuffers {
    fn new(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        pipelines: &ComputePipelines,
        draw: Option<&DrawResources>,
        config: &SwashConfig,
        bed: &dyn SwashBedSource,
    ) -> Self {
        let [nx, nz] = config.grid_size();
        // 16 vec4<f32> = 256 bytes; 32 vec2<f32> = 256 bytes (wgpu COPY_BYTES_PER_ROW_ALIGNMENT).
        let stride4 = nx.next_multiple_of(16);
        let stride2 = nx.next_multiple_of(32);
        let bytes4 = u64::from(stride4) * u64::from(nz) * 16;
        let bytes2 = u64::from(stride2) * u64::from(nz) * 8;
        let bed_bytes = u64::from(nx) * u64::from(nz) * 4;

        let align = device.limits().min_uniform_buffer_offset_alignment.max(256);
        let uniform_stride = (size_of::<SwashParamsUniform>() as u32).next_multiple_of(align);
        let uniform_bytes = u64::from(uniform_stride) * UNIFORM_SLOTS as u64;

        let uniform_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("swash params uniform"),
            size: uniform_bytes,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let uniform_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("swash uniform group"),
            layout: &pipelines.uniform_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer: &uniform_buf,
                    offset: 0,
                    size: wgpu::BufferSize::new(size_of::<SwashParamsUniform>() as u64),
                }),
            }],
        });

        let make_storage = |label: &str, size: u64| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: size.max(16),
                usage: wgpu::BufferUsages::STORAGE
                    | wgpu::BufferUsages::COPY_SRC
                    | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        };

        let state = [
            make_storage("swash state 0", bytes4),
            make_storage("swash state 1", bytes4),
        ];
        let bed_buf = make_storage("swash bed", bed_bytes);
        let surf_buf = make_storage("swash surface", bytes4);
        let slope_buf = make_storage("swash slope", bytes4);
        let foam = [
            make_storage("swash foam 0", bytes4),
            make_storage("swash foam 1", bytes4),
        ];
        let drift = [
            make_storage("swash drift 0", bytes4),
            make_storage("swash drift 1", bytes4),
        ];
        let wet_buf = make_storage("swash wetness", bytes2);

        let make_tex = |label: &str, format: wgpu::TextureFormat| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width: nx,
                    height: nz,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::COPY_DST
                    | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            })
        };

        let surf_tex = make_tex("swash surf tex", wgpu::TextureFormat::Rgba32Float);
        let slope_tex = make_tex("swash slope tex", wgpu::TextureFormat::Rgba32Float);
        let foam_tex = make_tex("swash foam tex", wgpu::TextureFormat::Rgba32Float);
        let drift_tex = make_tex("swash drift tex", wgpu::TextureFormat::Rgba32Float);
        let wet_tex = make_tex("swash wetness mask", wgpu::TextureFormat::Rg32Float);
        let state_tex = make_tex("swash state tex", wgpu::TextureFormat::Rgba32Float);
        let wet_view = wet_tex.create_view(&wgpu::TextureViewDescriptor::default());

        let draw_group = draw.map(|d| {
            let v_surf = surf_tex.create_view(&wgpu::TextureViewDescriptor::default());
            let v_slope = slope_tex.create_view(&wgpu::TextureViewDescriptor::default());
            let v_foam = foam_tex.create_view(&wgpu::TextureViewDescriptor::default());
            let v_drift = drift_tex.create_view(&wgpu::TextureViewDescriptor::default());
            let v_state = state_tex.create_view(&wgpu::TextureViewDescriptor::default());
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("swash draw group"),
                layout: &d.bind_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: d.uniform_buffer.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(&v_surf),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::TextureView(&v_slope),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: wgpu::BindingResource::TextureView(&v_foam),
                    },
                    wgpu::BindGroupEntry {
                        binding: 4,
                        resource: wgpu::BindingResource::TextureView(&v_drift),
                    },
                    wgpu::BindGroupEntry {
                        binding: 5,
                        resource: wgpu::BindingResource::TextureView(&wet_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 6,
                        resource: wgpu::BindingResource::TextureView(&v_state),
                    },
                ],
            })
        });

        let prepare_groups = std::array::from_fn(|p| {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("swash prepare group"),
                layout: &pipelines.prepare_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: state[p].as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: state[1 - p].as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 5,
                        resource: bed_buf.as_entire_binding(),
                    },
                ],
            })
        });

        let state_pair_groups = std::array::from_fn(|p| {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("swash state pair group"),
                layout: &pipelines.pair_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: state[p].as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: state[1 - p].as_entire_binding(),
                    },
                ],
            })
        });

        let compose_groups = std::array::from_fn(|p| {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("swash compose group"),
                layout: &pipelines.pair_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: state[p].as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: surf_buf.as_entire_binding(),
                    },
                ],
            })
        });

        let slope_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("swash slope group"),
            layout: &pipelines.pair_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: surf_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: slope_buf.as_entire_binding(),
                },
            ],
        });

        let foam_groups = std::array::from_fn(|sp| {
            std::array::from_fn(|fp| {
                device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("swash foam group"),
                    layout: &pipelines.foam_layout,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: state[sp].as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: surf_buf.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 2,
                            resource: foam[fp].as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 3,
                            resource: foam[1 - fp].as_entire_binding(),
                        },
                    ],
                })
            })
        });

        let drift_wet_groups = std::array::from_fn(|sp| {
            std::array::from_fn(|dp| {
                device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("swash drift wet group"),
                    layout: &pipelines.drift_wet_layout,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: state[sp].as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 2,
                            resource: drift[dp].as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 3,
                            resource: drift[1 - dp].as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 4,
                            resource: wet_buf.as_entire_binding(),
                        },
                    ],
                })
            })
        });

        let foam_pair_groups = std::array::from_fn(|p| {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("swash foam pair group"),
                layout: &pipelines.pair_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: foam[p].as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: foam[1 - p].as_entire_binding(),
                    },
                ],
            })
        });

        let drift_pair_groups = std::array::from_fn(|p| {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("swash drift pair group"),
                layout: &pipelines.pair_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: drift[p].as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: drift[1 - p].as_entire_binding(),
                    },
                ],
            })
        });

        // 8 vec4 buffers + 1 vec2 buffer + bed + uniform + 5 Rgba32Float + 1 Rg32Float textures.
        let tex_bytes = u64::from(nx) * u64::from(nz) * (5 * 16 + 8);
        let gpu_bytes = 8 * bytes4 + bytes2 + bed_bytes + uniform_bytes + tex_bytes;

        let mut out = Self {
            nx,
            nz,
            stride4,
            stride2,
            gpu_bytes,
            uniform_stride,
            uniform_buf,
            uniform_group,
            state,
            state_parity: 0,
            bed_buf,
            surf_buf,
            slope_buf,
            foam,
            foam_parity: 0,
            drift,
            drift_parity: 0,
            wet_buf,
            surf_tex,
            slope_tex,
            foam_tex,
            drift_tex,
            wet_tex,
            wet_view,
            state_tex,
            draw_group,
            prepare_groups,
            state_pair_groups,
            compose_groups,
            slope_group,
            foam_groups,
            drift_wet_groups,
            foam_pair_groups,
            drift_pair_groups,
        };
        out.initialize_from_bed(queue, config, bed);
        out
    }

    fn initialize_from_bed(&mut self, queue: &wgpu::Queue, config: &SwashConfig, bed: &dyn SwashBedSource) {
        let (nx, nz) = (self.nx as usize, self.nz as usize);
        let s4 = self.stride4 as usize;
        let s2 = self.stride2 as usize;
        let mut init_state = vec![[0.0f32; 4]; s4 * nz];
        let mut init_surf = vec![[0.0f32; 4]; s4 * nz];
        let mut init_foam = vec![[0.0f32; 4]; s4 * nz];
        let mut init_wet = vec![[0.0f32, -1.0f32]; s2 * nz];
        let mut bed_vals = vec![0.0f32; nx * nz];

        for j in 0..nz {
            for i in 0..nx {
                let [x, z] = config.cell_center(i as u32, j as u32);
                let b = bed.bed_height(x, z);
                let b = if b.is_finite() { b } else { config.sea_level };
                bed_vals[j * nx + i] = b;
                let h = (config.sea_level - b).max(0.0);
                let idx4 = j * s4 + i;
                init_state[idx4] = [h, 0.0, 0.0, b];
                init_surf[idx4] = [b + h, h, 0.0, 0.0];
                init_foam[idx4] = [0.0, 0.0, 0.0, b];
                if h >= SWASH_WETNESS_THRESHOLD {
                    init_wet[j * s2 + i] = [1.0, 0.0];
                }
            }
        }
        queue.write_buffer(&self.bed_buf, 0, bytemuck::cast_slice(&bed_vals));
        queue.write_buffer(&self.state[0], 0, bytemuck::cast_slice(&init_state));
        queue.write_buffer(&self.state[1], 0, bytemuck::cast_slice(&init_state));
        queue.write_buffer(&self.surf_buf, 0, bytemuck::cast_slice(&init_surf));
        queue.write_buffer(&self.foam[0], 0, bytemuck::cast_slice(&init_foam));
        queue.write_buffer(&self.foam[1], 0, bytemuck::cast_slice(&init_foam));
        queue.write_buffer(&self.wet_buf, 0, bytemuck::cast_slice(&init_wet));
        self.state_parity = 0;
        self.foam_parity = 0;
        self.drift_parity = 0;
    }

    fn upload_bed(&self, queue: &wgpu::Queue, config: &SwashConfig, bed: &dyn SwashBedSource) {
        let (nx, nz) = (self.nx as usize, self.nz as usize);
        let mut bed_vals = vec![0.0f32; nx * nz];
        for j in 0..nz {
            for i in 0..nx {
                let [x, z] = config.cell_center(i as u32, j as u32);
                let b = bed.bed_height(x, z);
                bed_vals[j * nx + i] = if b.is_finite() { b } else { config.sea_level };
            }
        }
        queue.write_buffer(&self.bed_buf, 0, bytemuck::cast_slice(&bed_vals));
    }

    fn upload_state(&mut self, queue: &wgpu::Queue, unpadded_state: &[[f32; 4]]) {
        let (nx, nz) = (self.nx as usize, self.nz as usize);
        let s4 = self.stride4 as usize;
        let mut padded = vec![[0.0f32; 4]; s4 * nz];
        let mut bed_vals = vec![0.0f32; nx * nz];
        for j in 0..nz {
            for i in 0..nx {
                let s = unpadded_state.get(j * nx + i).copied().unwrap_or([0.0; 4]);
                padded[j * s4 + i] = s;
                bed_vals[j * nx + i] = s[3];
            }
        }
        queue.write_buffer(&self.state[self.state_parity], 0, bytemuck::cast_slice(&padded));
        queue.write_buffer(&self.bed_buf, 0, bytemuck::cast_slice(&bed_vals));
    }

    fn copy_textures(&self, encoder: &mut wgpu::CommandEncoder) {
        let extent = wgpu::Extent3d {
            width: self.nx,
            height: self.nz,
            depth_or_array_layers: 1,
        };
        let layout4 = wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(self.stride4 * 16),
            rows_per_image: Some(self.nz),
        };
        let layout2 = wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(self.stride2 * 8),
            rows_per_image: Some(self.nz),
        };
        for (buf, tex) in [
            (&self.surf_buf, &self.surf_tex),
            (&self.slope_buf, &self.slope_tex),
            (&self.foam[self.foam_parity], &self.foam_tex),
            (&self.drift[self.drift_parity], &self.drift_tex),
            (&self.state[self.state_parity], &self.state_tex),
        ] {
            encoder.copy_buffer_to_texture(
                wgpu::TexelCopyBufferInfo {
                    buffer: buf,
                    layout: layout4,
                },
                tex.as_image_copy(),
                extent,
            );
        }
        encoder.copy_buffer_to_texture(
            wgpu::TexelCopyBufferInfo {
                buffer: &self.wet_buf,
                layout: layout2,
            },
            self.wet_tex.as_image_copy(),
            extent,
        );
    }
}

/// GPU shallow-water swash solver and shoreline renderer (ADR-16505).
pub struct SwashGpu {
    device: wgpu::Device,
    queue: wgpu::Queue,
    compute: ComputePipelines,
    draw: Option<DrawResources>,
    config: SwashConfig,
    strip: Option<StripBuffers>,
    sim_time: f32,
    drift_clock: f32,
    drift_mix: f32,
    fade_in_elapsed: f32,
    frames_stepped: u64,
    last_substeps: u32,
    deepest_estimate: f32,
    needs_reset: bool,
    bed_dirty: bool,
    last_gpu_ms: Option<f64>,
}

impl SwashGpu {
    /// Creates a GPU swash solver configured for `config` over `bed`.
    ///
    /// # Errors
    ///
    /// Returns [`RenderError`] if shader compilation or config validation fails.
    pub fn new(
        device: wgpu::Device,
        queue: wgpu::Queue,
        config: SwashConfig,
        bed: &dyn SwashBedSource,
        enable_draw: bool,
    ) -> Result<Self, RenderError> {
        config
            .validate()
            .map_err(|e| RenderError::Shader(format!("invalid swash config: {e}")))?;
        let compute = ComputePipelines::new(&device)?;
        let draw = if enable_draw {
            Some(DrawResources::new(&device)?)
        } else {
            None
        };
        let deepest = estimate_max_depth(&config, bed);
        let strip = StripBuffers::new(&device, &queue, &compute, draw.as_ref(), &config, bed);
        Ok(Self {
            device,
            queue,
            compute,
            draw,
            config,
            strip: Some(strip),
            sim_time: 0.0,
            drift_clock: 0.0,
            drift_mix: 0.0,
            fade_in_elapsed: 0.0,
            frames_stepped: 0,
            last_substeps: 0,
            deepest_estimate: deepest,
            needs_reset: false,
            bed_dirty: false,
            last_gpu_ms: None,
        })
    }

    /// Smooth temporal fade-in weight in `0.0..=1.0` (ramps over [`SWASH_FADE_IN_SECONDS`] on
    /// cold enable, reset, or non-overlapping jump; stays `1.0` during overlapping recenter).
    #[must_use]
    pub fn fade_in_weight(&self) -> f32 {
        smootherstep(self.fade_in_elapsed / SWASH_FADE_IN_SECONDS)
    }

    /// Creates the `@group(1)` scene/depth/ripple bind group for [`Self::draw`].
    #[must_use]
    pub fn create_scene_bind_group(
        &self,
        scene_view: &wgpu::TextureView,
        depth_view: &wgpu::TextureView,
        ripple_view: &wgpu::TextureView,
        ripple_sampler: &wgpu::Sampler,
        clamp_sampler: &wgpu::Sampler,
    ) -> Option<wgpu::BindGroup> {
        self.draw.as_ref().map(|d| {
            d.create_scene_group(
                &self.device,
                scene_view,
                depth_view,
                ripple_view,
                ripple_sampler,
                clamp_sampler,
            )
        })
    }

    /// Active strip configuration.
    #[must_use]
    pub const fn config(&self) -> &SwashConfig {
        &self.config
    }

    /// Current elapsed simulation time (s).
    #[must_use]
    pub const fn sim_time(&self) -> f32 {
        self.sim_time
    }

    /// Dual-phase drift blend weight `weight_b` in `0..=1`.
    #[must_use]
    pub const fn drift_mix(&self) -> f32 {
        self.drift_mix
    }

    /// Rebuilds the strip buffers for a new [`SwashConfig`] and bed, or smoothly recenters in
    /// place without resetting when grid geometry and orientation are unchanged and the footprints
    /// overlap (ADR-16528).
    ///
    /// # Errors
    ///
    /// Returns [`SwashError`] if `config` fails validation.
    pub fn reconfigure(&mut self, config: SwashConfig, bed: &dyn SwashBedSource) -> Result<(), SwashError> {
        config.validate()?;
        let same_grid = self.strip.is_some()
            && self.config.grid_size() == config.grid_size()
            && (self.config.cell_size - config.cell_size).abs() < 1.0e-6
            && (self.config.yaw - config.yaw).abs() < 1.0e-5;
        if same_grid {
            let new_origin = config.origin;
            let old_origin = self.config.origin;
            self.config = config;
            self.config.origin = old_origin;
            if self.recenter(new_origin, bed) {
                return Ok(());
            }
            self.config.origin = new_origin;
        }
        self.deepest_estimate = estimate_max_depth(&config, bed);
        self.config = config;
        self.strip = Some(StripBuffers::new(
            &self.device,
            &self.queue,
            &self.compute,
            self.draw.as_ref(),
            &config,
            bed,
        ));
        self.sim_time = 0.0;
        self.drift_clock = 0.0;
        self.drift_mix = 0.0;
        self.fade_in_elapsed = 0.0;
        self.frames_stepped = 0;
        self.last_substeps = 0;
        self.needs_reset = false;
        self.bed_dirty = false;
        Ok(())
    }

    /// Shifts the strip to `new_origin` (snapped to the cell lattice in strip-local space) on the
    /// GPU without stalling or resetting overlapping water, foam, drift, or wetness (ADR-16528).
    ///
    /// Returns `true` if the move overlapped and preserved state; returns `false` if the jump was
    /// larger than the strip (in which case the caller or next step re-initializes with a smooth
    /// temporal fade-in).
    pub fn recenter(&mut self, new_origin: [f32; 2], bed: &dyn SwashBedSource) -> bool {
        if !new_origin[0].is_finite() || !new_origin[1].is_finite() {
            return false;
        }
        let Some(strip) = self.strip.as_mut() else {
            return false;
        };
        let dx = self.config.cell_size;
        let [dlx, dlz] = self.config.local_coords(new_origin[0], new_origin[1]);
        let di = (dlx / dx).round() as i32;
        let dj = (dlz / dx).round() as i32;
        if di == 0 && dj == 0 {
            return true;
        }
        if di.unsigned_abs() >= strip.nx || dj.unsigned_abs() >= strip.nz {
            return false;
        }
        let (ax, az) = self.config.strip_axes();
        self.config.origin = [
            self.config.origin[0] + (di as f32 * dx) * ax[0] + (dj as f32 * dx) * az[0],
            self.config.origin[1] + (di as f32 * dx) * ax[1] + (dj as f32 * dx) * az[1],
        ];
        self.deepest_estimate = self.deepest_estimate.max(estimate_max_depth(&self.config, bed));
        strip.upload_bed(&self.queue, &self.config, bed);

        let dir = self.config.unit_wave_dir();
        let (sy, cy) = self.config.yaw.sin_cos();
        let u = SwashParamsUniform {
            grid: [strip.nx, strip.nz, strip.stride4, strip.stride2],
            flags: [self.config.rim_edges, 0, 2, 1],
            timing: [1.0 / 60.0, dx, 1.0 / 60.0, self.sim_time],
            world: [
                self.config.origin[0],
                self.config.origin[1],
                self.config.sea_level,
                self.config.gravity,
            ],
            phys: [
                self.config.manning,
                self.config.calm,
                self.config.rim_width,
                self.config.breaking_index,
            ],
            surf: [
                self.config.foam_gain,
                self.config.foam_life,
                self.config.wet_dry_seconds,
                self.sim_time,
            ],
            wave: [
                self.config.wave_amplitude,
                self.config.wave_period,
                dir[0],
                dir[1],
            ],
            orient: [cy, sy, self.config.wave_variation, self.config.side_taper_width()],
            shift_seed: [di, dj, self.config.wave_seed as i32, 0],
        };
        self.queue
            .write_buffer(&strip.uniform_buf, 0, bytemuck::bytes_of(&u));

        let wet_bytes = u64::from(strip.stride2) * u64::from(strip.nz) * 8;
        let wet_copy = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("swash wet recenter copy"),
            size: wet_bytes.max(16),
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let next_state_parity = 1 - strip.state_parity;
        let wet_recenter_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("swash wet recenter group"),
            layout: &self.compute.recenter_wet_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: strip.state[next_state_parity].as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: strip.wet_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 6,
                    resource: wet_copy.as_entire_binding(),
                },
            ],
        });

        let gx = strip.nx.div_ceil(WORKGROUP);
        let gy = strip.nz.div_ceil(WORKGROUP);
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("swash recenter"),
            });
        encoder.copy_buffer_to_buffer(&strip.wet_buf, 0, &wet_copy, 0, wet_bytes);
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("swash recenter"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.compute.prepare);
            pass.set_bind_group(0, &strip.uniform_group, &[0]);
            pass.set_bind_group(1, &strip.prepare_groups[strip.state_parity], &[]);
            pass.dispatch_workgroups(gx, gy, 1);
            strip.state_parity = next_state_parity;

            pass.set_pipeline(&self.compute.recenter_vec4);
            pass.set_bind_group(0, &strip.uniform_group, &[0]);
            pass.set_bind_group(1, &strip.foam_pair_groups[strip.foam_parity], &[]);
            pass.dispatch_workgroups(gx, gy, 1);
            strip.foam_parity = 1 - strip.foam_parity;

            pass.set_bind_group(1, &strip.drift_pair_groups[strip.drift_parity], &[]);
            pass.dispatch_workgroups(gx, gy, 1);
            strip.drift_parity = 1 - strip.drift_parity;

            pass.set_pipeline(&self.compute.recenter_wet);
            pass.set_bind_group(0, &strip.uniform_group, &[0]);
            pass.set_bind_group(1, &wet_recenter_group, &[]);
            pass.dispatch_workgroups(gx, gy, 1);

            pass.set_pipeline(&self.compute.surf_compose);
            pass.set_bind_group(0, &strip.uniform_group, &[0]);
            pass.set_bind_group(1, &strip.compose_groups[strip.state_parity], &[]);
            pass.dispatch_workgroups(gx, gy, 1);

            pass.set_pipeline(&self.compute.surf_slope);
            pass.set_bind_group(0, &strip.uniform_group, &[0]);
            pass.set_bind_group(1, &strip.slope_group, &[]);
            pass.dispatch_workgroups(gx, gy, 1);
        }
        strip.copy_textures(&mut encoder);
        self.queue.submit([encoder.finish()]);
        self.bed_dirty = false;
        true
    }

    /// Uploads updated bed heights from `bed` (e.g. after [`crate::apply_crater`]) while
    /// preserving water depth per cell on the next step.
    pub fn sync_bed(&mut self, bed: &dyn SwashBedSource) {
        self.deepest_estimate = self.deepest_estimate.max(estimate_max_depth(&self.config, bed));
        if let Some(strip) = &self.strip {
            strip.upload_bed(&self.queue, &self.config, bed);
            self.bed_dirty = true;
        }
    }

    /// Replaces the whole bed with `bed` and restarts the strip from still sea level over it.
    ///
    /// Unlike [`Self::sync_bed`], which keeps each cell's water depth through a local edit, this
    /// leaves no water of the old beach standing on the new one.
    pub fn rebuild_bed(&mut self, bed: &dyn SwashBedSource) {
        self.deepest_estimate = estimate_max_depth(&self.config, bed);
        if let Some(strip) = &mut self.strip {
            strip.initialize_from_bed(&self.queue, &self.config, bed);
            self.bed_dirty = false;
            self.reset();
        }
    }

    /// Uploads an explicit unpadded `[h, u, v, bed]` state array directly onto the GPU (used by
    /// parity and analytic tests).
    pub fn upload_state(&mut self, unpadded_state: &[[f32; 4]]) {
        let deepest = unpadded_state.iter().map(|s| s[0]).fold(0.05f32, f32::max);
        self.deepest_estimate = deepest;
        if let Some(strip) = &mut self.strip {
            strip.upload_state(&self.queue, unpadded_state);
            self.needs_reset = false;
            self.bed_dirty = false;
        }
    }

    /// Schedules a reset back to still sea level on the next step.
    pub fn reset(&mut self) {
        self.needs_reset = true;
        self.sim_time = 0.0;
        self.drift_clock = 0.0;
        self.drift_mix = 0.0;
        self.fade_in_elapsed = 0.0;
        self.frames_stepped = 0;
    }

    /// Chooses the adaptive Courant substep count and substep `dt` for a frame of `frame_dt`.
    #[must_use]
    pub fn choose_substeps(&self, frame_dt: f32) -> (u32, f32) {
        let dx = self.config.cell_size;
        let deepest = (self.deepest_estimate + 0.9 * self.config.wave_amplitude + 0.2).max(0.05);
        let dt_wave = (0.62 * dx) / ((self.config.gravity * deepest).sqrt() + 1.6);
        let dt_flow = (SWASH_FLOW_COURANT_DEEP * dx) / 1.0;
        let dt_max = dt_wave.min(dt_flow);
        let steps = ((frame_dt / dt_max).ceil() as u32).clamp(1, SWASH_MAX_SUBSTEPS);
        let dt = (frame_dt / steps as f32).min(dt_max);
        (steps, dt)
    }

    /// Encodes one frame of B1 shallow-water substeps, B2 surf pass, and texture copies onto
    /// `encoder`. Returns the number of shallow-water substeps recorded.
    pub fn step(&mut self, encoder: &mut wgpu::CommandEncoder, frame_dt: f32) -> u32 {
        self.step_with_timestamps(encoder, frame_dt, None, false)
    }

    /// Same as [`Self::step`], optionally recording GPU timestamps at indices `0..=1` (compute)
    /// and (when `encoder_stamps` is true) `2..=3` (copy) of `queries`.
    fn step_with_timestamps(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        frame_dt: f32,
        queries: Option<&wgpu::QuerySet>,
        encoder_stamps: bool,
    ) -> u32 {
        let _span = tracing::info_span!("swash_gpu_step").entered();
        if !frame_dt.is_finite() || frame_dt <= 0.0 {
            return 0;
        }
        let (steps, dt) = self.choose_substeps(frame_dt);
        let Some(strip) = self.strip.as_mut() else {
            return 0;
        };

        let half = SWASH_DRIFT_PERIOD * 0.5;
        let before = (self.drift_clock / half).floor() as i64;
        self.drift_clock += frame_dt;
        let now = (self.drift_clock / half).floor() as i64;
        let drift_reset: u32 = if self.needs_reset {
            3
        } else if now != before {
            if (now & 1) == 0 { 1 } else { 2 }
        } else {
            0
        };
        let phase = (self.drift_clock % SWASH_DRIFT_PERIOD) / SWASH_DRIFT_PERIOD;
        self.drift_mix = (1.0 - 2.0 * phase).abs();

        let end_sim_time = self.sim_time + dt * steps as f32;
        let dir = self.config.unit_wave_dir();
        let (sy, cy) = self.config.yaw.sin_cos();
        let make_params = |sub_time: f32, reset: bool, bed_sync: bool| SwashParamsUniform {
            grid: [strip.nx, strip.nz, strip.stride4, strip.stride2],
            flags: [
                self.config.rim_edges,
                drift_reset,
                u32::from(reset),
                u32::from(bed_sync),
            ],
            timing: [dt, self.config.cell_size, frame_dt, sub_time],
            world: [
                self.config.origin[0],
                self.config.origin[1],
                self.config.sea_level,
                self.config.gravity,
            ],
            phys: [
                self.config.manning,
                self.config.calm,
                self.config.rim_width,
                self.config.breaking_index,
            ],
            surf: [
                self.config.foam_gain,
                self.config.foam_life,
                self.config.wet_dry_seconds,
                end_sim_time,
            ],
            wave: [
                self.config.wave_amplitude,
                self.config.wave_period,
                dir[0],
                dir[1],
            ],
            orient: [cy, sy, self.config.wave_variation, self.config.side_taper_width()],
            shift_seed: [0, 0, self.config.wave_seed as i32, 0],
        };

        // Write all uniform slots into one staging slice so one queue write feeds every dispatch.
        let slot_stride = strip.uniform_stride as usize;
        let mut uniform_bytes = vec![0u8; slot_stride * UNIFORM_SLOTS];
        let mut write_slot = |slot: usize, u: SwashParamsUniform| {
            let offset = slot * slot_stride;
            let raw = bytemuck::bytes_of(&u);
            uniform_bytes[offset..offset + raw.len()].copy_from_slice(raw);
        };
        write_slot(0, make_params(self.sim_time, self.needs_reset, self.bed_dirty));
        for s in 0..steps as usize {
            let sub_time = self.sim_time + dt * (s + 1) as f32;
            write_slot(1 + s, make_params(sub_time, false, false));
        }
        let surf_slot = 1 + steps as usize;
        write_slot(surf_slot, make_params(end_sim_time, self.needs_reset, false));
        self.queue.write_buffer(&strip.uniform_buf, 0, &uniform_bytes);

        let gx = strip.nx.div_ceil(WORKGROUP);
        let gy = strip.nz.div_ceil(WORKGROUP);

        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some(SWASH_PASS_NAME),
                timestamp_writes: queries.map(|q| wgpu::ComputePassTimestampWrites {
                    query_set: q,
                    beginning_of_pass_write_index: Some(0),
                    end_of_pass_write_index: Some(1),
                }),
            });

            if self.needs_reset || self.bed_dirty {
                pass.set_pipeline(&self.compute.prepare);
                pass.set_bind_group(0, &strip.uniform_group, &[0]);
                pass.set_bind_group(1, &strip.prepare_groups[strip.state_parity], &[]);
                pass.dispatch_workgroups(gx, gy, 1);
                strip.state_parity = 1 - strip.state_parity;
            }

            for s in 0..steps as usize {
                let dyn_off = ((1 + s) * slot_stride) as u32;
                pass.set_pipeline(&self.compute.momentum);
                pass.set_bind_group(0, &strip.uniform_group, &[dyn_off]);
                pass.set_bind_group(1, &strip.state_pair_groups[strip.state_parity], &[]);
                pass.dispatch_workgroups(gx, gy, 1);
                strip.state_parity = 1 - strip.state_parity;

                pass.set_pipeline(&self.compute.continuity);
                pass.set_bind_group(0, &strip.uniform_group, &[dyn_off]);
                pass.set_bind_group(1, &strip.state_pair_groups[strip.state_parity], &[]);
                pass.dispatch_workgroups(gx, gy, 1);
                strip.state_parity = 1 - strip.state_parity;
            }

            let surf_off = (surf_slot * slot_stride) as u32;
            pass.set_pipeline(&self.compute.surf_compose);
            pass.set_bind_group(0, &strip.uniform_group, &[surf_off]);
            pass.set_bind_group(1, &strip.compose_groups[strip.state_parity], &[]);
            pass.dispatch_workgroups(gx, gy, 1);

            pass.set_pipeline(&self.compute.surf_slope);
            pass.set_bind_group(0, &strip.uniform_group, &[surf_off]);
            pass.set_bind_group(1, &strip.slope_group, &[]);
            pass.dispatch_workgroups(gx, gy, 1);

            pass.set_pipeline(&self.compute.surf_foam);
            pass.set_bind_group(0, &strip.uniform_group, &[surf_off]);
            pass.set_bind_group(1, &strip.foam_groups[strip.state_parity][strip.foam_parity], &[]);
            pass.dispatch_workgroups(gx, gy, 1);
            strip.foam_parity = 1 - strip.foam_parity;

            pass.set_pipeline(&self.compute.surf_drift_wet);
            pass.set_bind_group(0, &strip.uniform_group, &[surf_off]);
            pass.set_bind_group(
                1,
                &strip.drift_wet_groups[strip.state_parity][strip.drift_parity],
                &[],
            );
            pass.dispatch_workgroups(gx, gy, 1);
            strip.drift_parity = 1 - strip.drift_parity;
        }

        if encoder_stamps && let Some(q) = queries {
            encoder.write_timestamp(q, 2);
        }
        strip.copy_textures(encoder);
        if encoder_stamps && let Some(q) = queries {
            encoder.write_timestamp(q, 3);
        }

        self.sim_time = end_sim_time;
        self.fade_in_elapsed = (self.fade_in_elapsed + frame_dt).min(SWASH_FADE_IN_SECONDS);
        self.last_substeps = steps;
        self.frames_stepped += 1;
        self.needs_reset = false;
        self.bed_dirty = false;
        steps
    }

    /// Returns the exported [`SwashWetnessMask`] carrying the live `Rg32Float` GPU texture view.
    #[must_use]
    pub fn wetness_mask(&self) -> SwashWetnessMask {
        let Some(strip) = &self.strip else {
            return SwashWetnessMask::default();
        };
        SwashWetnessMask {
            origin: self.config.origin,
            yaw: self.config.yaw,
            grid_size: [strip.nx, strip.nz],
            cell_size: self.config.cell_size,
            sim_time_s: self.sim_time,
            format: wgpu::TextureFormat::Rg32Float,
            texture_view: Some(strip.wet_view.clone()),
            cpu_cells: None,
        }
    }

    /// Mesh vertex stride (`1` or `2` cells per quad) keeping draw vertex counts bounded on huge
    /// strips.
    #[must_use]
    pub fn mesh_step(&self) -> u32 {
        let Some(strip) = &self.strip else {
            return 1;
        };
        if u64::from(strip.nx) * u64::from(strip.nz) > 131_072 {
            2
        } else {
            1
        }
    }

    /// Draws the shoreline swash sheet, bore foam, and receded wet-sand sheen into `pass`.
    pub fn draw(
        &mut self,
        pass: &mut wgpu::RenderPass<'_>,
        format: wgpu::TextureFormat,
        draw_params: &SwashDrawUniform,
        scene_group: &wgpu::BindGroup,
    ) {
        let (Some(draw), Some(strip)) = (self.draw.as_mut(), self.strip.as_ref()) else {
            return;
        };
        let Some(group) = strip.draw_group.as_ref() else {
            return;
        };
        self.queue
            .write_buffer(&draw.uniform_buffer, 0, bytemuck::bytes_of(draw_params));
        let step_cells = (draw_params.grid[2].max(1.0)) as u32;
        let cols = (strip.nx - 1) / step_cells + 1;
        let rows = (strip.nz - 1) / step_cells + 1;
        if cols < 2 || rows < 2 {
            return;
        }
        let vertex_count = (cols - 1) * (rows - 1) * 6;
        let pipeline = draw.pipeline(&self.device, format);
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, group, &[]);
        pass.set_bind_group(1, scene_group, &[]);
        pass.draw(0..vertex_count, 0..1);
    }

    /// Lightweight metadata stats without triggering a GPU readback stall.
    #[must_use]
    pub fn stats(&self) -> SwashStats {
        let (grid_size, gpu_bytes) = self
            .strip
            .as_ref()
            .map_or(([0, 0], 0), |s| ([s.nx, s.nz], s.gpu_bytes));
        SwashStats {
            enabled: self.strip.is_some(),
            grid_size,
            strip_size: self.config.strip_size,
            cell_size: self.config.cell_size,
            frames_stepped: self.frames_stepped,
            last_substeps: self.last_substeps,
            sim_time_s: self.sim_time,
            drift_mix: self.drift_mix,
            gpu_bytes,
            last_gpu_ms: self.last_gpu_ms,
            ..SwashStats::default()
        }
    }

    /// Reads back the current GPU state, surface, foam, and wetness buffers. Blocks until the GPU
    /// completes.
    ///
    /// # Errors
    ///
    /// Returns [`RenderError`] if mapping or device polling fails.
    pub fn readback(&self) -> Result<SwashReadback, RenderError> {
        let strip = self
            .strip
            .as_ref()
            .ok_or_else(|| RenderError::Readback("swash GPU strip is not initialized".into()))?;
        let (nx, nz) = (strip.nx as usize, strip.nz as usize);
        let s4 = strip.stride4 as usize;
        let s2 = strip.stride2 as usize;
        let bytes4 = (s4 * nz * 16) as u64;
        let bytes2 = (s2 * nz * 8) as u64;

        let stage = |label: &str, size: u64| {
            self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: size.max(16),
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        };
        let st_buf = stage("swash rb state", bytes4);
        let sf_buf = stage("swash rb surf", bytes4);
        let fm_buf = stage("swash rb foam", bytes4);
        let wt_buf = stage("swash rb wet", bytes2);

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("swash readback"),
            });
        encoder.copy_buffer_to_buffer(&strip.state[strip.state_parity], 0, &st_buf, 0, bytes4);
        encoder.copy_buffer_to_buffer(&strip.surf_buf, 0, &sf_buf, 0, bytes4);
        encoder.copy_buffer_to_buffer(&strip.foam[strip.foam_parity], 0, &fm_buf, 0, bytes4);
        encoder.copy_buffer_to_buffer(&strip.wet_buf, 0, &wt_buf, 0, bytes2);
        self.queue.submit([encoder.finish()]);

        let map_vec4 = |buf: &wgpu::Buffer| -> Result<Vec<[f32; 4]>, RenderError> {
            let (tx, rx) = std::sync::mpsc::channel();
            buf.slice(..).map_async(wgpu::MapMode::Read, move |r| {
                let _ = tx.send(r);
            });
            self.device
                .poll(wgpu::PollType::wait_indefinitely())
                .map_err(RenderError::Poll)?;
            rx.recv()
                .map_err(|_| RenderError::Readback("swash map callback dropped".into()))?
                .map_err(|e| RenderError::Readback(e.to_string()))?;
            let mapped = buf
                .slice(..)
                .get_mapped_range()
                .map_err(|e| RenderError::Readback(e.to_string()))?;
            let padded: &[[f32; 4]] = bytemuck::cast_slice(&mapped);
            let mut out = Vec::with_capacity(nx * nz);
            for j in 0..nz {
                out.extend_from_slice(&padded[j * s4..j * s4 + nx]);
            }
            drop(mapped);
            buf.unmap();
            Ok(out)
        };

        let map_vec2 = |buf: &wgpu::Buffer| -> Result<Vec<[f32; 2]>, RenderError> {
            let (tx, rx) = std::sync::mpsc::channel();
            buf.slice(..).map_async(wgpu::MapMode::Read, move |r| {
                let _ = tx.send(r);
            });
            self.device
                .poll(wgpu::PollType::wait_indefinitely())
                .map_err(RenderError::Poll)?;
            rx.recv()
                .map_err(|_| RenderError::Readback("swash wet map callback dropped".into()))?
                .map_err(|e| RenderError::Readback(e.to_string()))?;
            let mapped = buf
                .slice(..)
                .get_mapped_range()
                .map_err(|e| RenderError::Readback(e.to_string()))?;
            let padded: &[[f32; 2]] = bytemuck::cast_slice(&mapped);
            let mut out = Vec::with_capacity(nx * nz);
            for j in 0..nz {
                out.extend_from_slice(&padded[j * s2..j * s2 + nx]);
            }
            drop(mapped);
            buf.unmap();
            Ok(out)
        };

        Ok(SwashReadback {
            grid_size: [strip.nx, strip.nz],
            state: map_vec4(&st_buf)?,
            surface: map_vec4(&sf_buf)?,
            foam: map_vec4(&fm_buf)?,
            wetness: map_vec2(&wt_buf)?,
        })
    }

    /// Reads back the live GPU strip and computes full [`SwashStats`] including volume, max depth,
    /// max speed, foam, and wetness cell counts.
    ///
    /// # Errors
    ///
    /// Returns [`RenderError`] if GPU readback fails.
    pub fn stats_with_readback(&self) -> Result<SwashStats, RenderError> {
        let rb = self.readback()?;
        let mut st = self.stats();
        let area = f64::from(self.config.cell_size) * f64::from(self.config.cell_size);
        let mut vol = 0.0f64;
        let mut max_depth = 0.0f32;
        let mut max_speed = 0.0f32;
        let mut wet_cells = 0u32;
        let mut damp_cells = 0u32;
        let mut max_foam = 0.0f32;
        let mut foam_sum = 0.0f64;
        let mut bore_cells = 0u32;
        for idx in 0..rb.state.len() {
            let s = rb.state[idx];
            vol += f64::from(s[0]);
            max_depth = max_depth.max(s[0]);
            max_speed = max_speed.max((s[1] * s[1] + s[2] * s[2]).sqrt());
            if s[0] > SWASH_DRY {
                wet_cells += 1;
                foam_sum += f64::from(rb.foam[idx][0]);
            }
            if rb.wetness[idx][0] > 0.05 {
                damp_cells += 1;
            }
            max_foam = max_foam.max(rb.foam[idx][0]);
            if rb.surface[idx][2] > 0.05 {
                bore_cells += 1;
            }
        }
        st.water_volume_m3 = vol * area;
        st.max_depth_m = max_depth;
        st.max_speed_m_s = max_speed;
        st.wet_cells = wet_cells;
        st.damp_cells = damp_cells;
        st.max_foam = max_foam;
        st.mean_foam = if wet_cells > 0 {
            (foam_sum / f64::from(wet_cells)) as f32
        } else {
            0.0
        };
        st.bore_cells = bore_cells;
        Ok(st)
    }

    /// Times the GPU compute pass and texture copy on an isolated strip over `frames` frames
    /// (after 4 warm-up frames), returning median GPU timestamp and wall submit timings.
    ///
    /// # Errors
    ///
    /// Returns [`RenderError`] if shader setup, submission, or timestamp readback fails.
    pub fn measure_cost(
        device: &RenderDevice,
        config: SwashConfig,
        bed: &dyn SwashBedSource,
        frames: u32,
    ) -> Result<SwashCost, RenderError> {
        let mut gpu = Self::new(device.device.clone(), device.queue.clone(), config, bed, false)?;
        let features = device.device.features();
        let timed = features.contains(wgpu::Features::TIMESTAMP_QUERY);
        let encoder_stamps = timed && features.contains(wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS);
        let query_count = if encoder_stamps { 4u32 } else { 2u32 };
        let query_bytes = u64::from(query_count) * 8;
        let queries = timed.then(|| {
            device.device.create_query_set(&wgpu::QuerySetDescriptor {
                label: Some("swash cost timestamps"),
                ty: wgpu::QueryType::Timestamp,
                count: query_count,
            })
        });
        let resolve = timed.then(|| {
            device.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("swash cost resolve"),
                size: query_bytes,
                usage: wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: false,
            })
        });
        let readback = timed.then(|| {
            device.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("swash cost readback"),
                size: query_bytes,
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        });

        let period_ns = f64::from(device.queue.get_timestamp_period());
        let n_frames = frames.max(1);
        let mut submit_samples = Vec::with_capacity(n_frames as usize);
        let mut compute_samples = Vec::with_capacity(n_frames as usize);
        let mut copy_samples = Vec::with_capacity(n_frames as usize);
        let mut substeps_last = 0u32;

        for f in 0..(n_frames + 4) {
            let mut encoder = device
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("swash cost frame"),
                });
            substeps_last =
                gpu.step_with_timestamps(&mut encoder, 1.0 / 60.0, queries.as_ref(), encoder_stamps);
            if let (Some(q), Some(res), Some(rb)) = (&queries, &resolve, &readback) {
                encoder.resolve_query_set(q, 0..query_count, res, 0);
                encoder.copy_buffer_to_buffer(res, 0, rb, 0, query_bytes);
            }
            let start = Instant::now();
            device.queue.submit([encoder.finish()]);
            if let Some(rb) = &readback {
                let (tx, rx) = std::sync::mpsc::channel();
                rb.slice(..).map_async(wgpu::MapMode::Read, move |r| {
                    let _ = tx.send(r);
                });
                device
                    .device
                    .poll(wgpu::PollType::wait_indefinitely())
                    .map_err(RenderError::Poll)?;
                rx.recv()
                    .map_err(|_| RenderError::Readback("timestamp map dropped".into()))?
                    .map_err(|e| RenderError::Readback(e.to_string()))?;
                let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
                let mapped = rb
                    .slice(..)
                    .get_mapped_range()
                    .map_err(|e| RenderError::Readback(e.to_string()))?;
                let ticks: &[u64] = bytemuck::cast_slice(&mapped);
                if f >= 4 {
                    submit_samples.push(elapsed_ms);
                    let comp_ns = ticks[1].saturating_sub(ticks[0]) as f64 * period_ns;
                    compute_samples.push(comp_ns * 1.0e-6);
                    if encoder_stamps && ticks.len() >= 4 {
                        let copy_ns = ticks[3].saturating_sub(ticks[2]) as f64 * period_ns;
                        copy_samples.push(copy_ns * 1.0e-6);
                    }
                }
                drop(mapped);
                rb.unmap();
            } else {
                device
                    .device
                    .poll(wgpu::PollType::wait_indefinitely())
                    .map_err(RenderError::Poll)?;
                if f >= 4 {
                    submit_samples.push(start.elapsed().as_secs_f64() * 1000.0);
                }
            }
        }

        let median = |mut v: Vec<f64>| {
            v.sort_by(|a, b| a.total_cmp(b));
            v[v.len() / 2]
        };
        let stats = gpu.stats();
        Ok(SwashCost {
            grid_size: stats.grid_size,
            strip_size: config.strip_size,
            cell_size: config.cell_size,
            frames: n_frames,
            substeps_per_frame: substeps_last,
            gpu_bytes: stats.gpu_bytes,
            compute_ms: (!compute_samples.is_empty()).then(|| median(compute_samples)),
            copy_ms: (!copy_samples.is_empty()).then(|| median(copy_samples)),
            submit_ms: median(submit_samples),
        })
    }
}

fn estimate_max_depth(config: &SwashConfig, bed: &dyn SwashBedSource) -> f32 {
    let [nx, nz] = config.grid_size();
    let step_x = (nx / 32).max(1);
    let step_z = (nz / 32).max(1);
    let mut deepest = 0.05f32;
    let mut j = 0;
    while j < nz {
        let mut i = 0;
        while i < nx {
            let [x, z] = config.cell_center(i, j);
            let b = bed.bed_height(x, z);
            if b.is_finite() {
                deepest = deepest.max((config.sea_level - b).max(0.0));
            }
            i += step_x;
        }
        j += step_z;
    }
    deepest
}

/// Shader-contract rows matching [`SwashParamsUniform`] and [`SwashDrawUniform`] against
/// `water_swash.wgsl` and `water_swash_draw.wgsl`.
pub(crate) fn contract_rows() -> Vec<regia_render::ContractRow> {
    vec![
        regia_render::contract_row!(
            "water_swash.wgsl",
            "SwashParams",
            SwashParamsUniform {
                grid,
                flags,
                timing,
                world,
                phys,
                surf,
                wave,
                orient,
                shift_seed
            }
        ),
        regia_render::contract_row!(
            "water_swash_draw.wgsl",
            "SwashDrawParams",
            SwashDrawUniform {
                view_proj,
                inv_view_proj,
                eye,
                sun_dir,
                sun_color,
                sky_zenith,
                sky_horizon,
                strip,
                grid,
                orient,
                margins,
                absorption,
                scatter,
                surface,
                screen,
                depth_mode,
                flow,
                scroll,
                optics,
                owned
            }
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::water_body::swash::{AnalyticBed, RIM_EDGE_NEG_Z, SwashSim};
    use crate::{Crater, TerrainMap, apply_crater};

    #[test]
    fn swash_shaders_parse_and_pass_dx12_checks() {
        for (name, src) in [
            ("water_swash.wgsl", SWASH_SHADER),
            ("water_swash_draw.wgsl", SWASH_DRAW_SHADER),
        ] {
            let _module =
                naga::front::wgsl::parse_str(src).unwrap_or_else(|e| panic!("{name} failed naga parse: {e}"));
            let layout_errs = regia_render::wgsl_function_layout_errors(name, src)
                .unwrap_or_else(|e| panic!("{name} failed layout parse: {e}"));
            assert!(layout_errs.is_empty(), "{name} layout errors: {layout_errs:?}");
            let dx12 = regia_render::shader_hlsl::wgsl_dx12_problems(&[(name, src)]);
            assert!(dx12.is_empty(), "{name} DX12 HLSL problems: {dx12:?}");
        }
    }

    #[test]
    fn gpu_matches_cpu_reference_on_runup_and_crater_flood() {
        let device = RenderDevice::shared_headless().expect("headless GPU device");
        let cfg = SwashConfig {
            origin: [0.0, 0.0],
            strip_size: [16.0, 16.0],
            cell_size: 0.5,
            sea_level: 0.0,
            rim_width: 4.0,
            rim_edges: RIM_EDGE_NEG_Z,
            wave_amplitude: 0.30,
            wave_period: 5.0,
            wave_dir: [0.0, 1.0],
            ..SwashConfig::default()
        };
        let bed = AnalyticBed::new(|_, z| (z - 2.0) * 0.12);
        let mut cpu = SwashSim::new(cfg, &bed).expect("cpu sim");
        let mut gpu =
            SwashGpu::new(device.device.clone(), device.queue.clone(), cfg, &bed, true).expect("gpu sim");

        // Advance both by 15 frames at identical fixed dt (matching substep count via identical depth).
        for _ in 0..15 {
            cpu.step(1.0 / 60.0);
            let mut enc = device
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("swash parity step"),
                });
            gpu.step(&mut enc, 1.0 / 60.0);
            device.queue.submit([enc.finish()]);
        }
        let rb = gpu.readback().expect("gpu readback");
        assert_eq!(rb.grid_size, cpu.grid_size());

        let mut max_h_err = 0.0f32;
        let mut max_wet_err = 0.0f32;
        for idx in 0..rb.state.len() {
            assert!(rb.state[idx].iter().all(|v| v.is_finite()), "GPU NaN at {idx}");
            max_h_err = max_h_err.max((rb.state[idx][0] - cpu.state()[idx][0]).abs());
            max_wet_err = max_wet_err.max((rb.wetness[idx][0] - cpu.wetness()[idx][0]).abs());
        }
        assert!(
            max_h_err < 0.02,
            "GPU vs CPU water depth diverged: max_h_err={max_h_err}"
        );
        assert!(
            max_wet_err < 0.05,
            "GPU vs CPU wetness diverged: max_wet_err={max_wet_err}"
        );

        // Now verify GPU crater flood conserves volume after bed sync.
        let n = 33u32;
        let span = 16.0f32;
        let mut heights = Vec::with_capacity((n * n) as usize);
        for row in 0..n {
            let z = (row as f32 / (n - 1) as f32 - 0.5) * span;
            let h = if z < -0.5 {
                -0.5
            } else if z < 0.5 {
                -0.5 + (z + 0.5) * 0.7
            } else {
                0.2
            };
            for _ in 0..n {
                heights.push(h);
            }
        }
        let mut map = TerrainMap::from_heights(n, n, heights, span, 1.0, 0.0).expect("map");
        let closed = SwashConfig {
            origin: [0.0, 0.0],
            strip_size: [16.0, 16.0],
            cell_size: 0.5,
            sea_level: 0.0,
            rim_width: 0.0,
            rim_edges: 0,
            ..SwashConfig::default()
        };
        gpu.reconfigure(closed, &map).expect("reconfigure");
        let st_before = gpu.stats_with_readback().expect("stats before");
        apply_crater(
            &mut map,
            &Crater {
                center: [0.0, 1.0],
                radius: 2.5,
                depth: 0.9,
                rim_height: 0.0,
            },
        )
        .expect("crater");
        gpu.sync_bed(&map);
        for _ in 0..90 {
            let mut enc = device
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("swash crater step"),
                });
            gpu.step(&mut enc, 1.0 / 30.0);
            device.queue.submit([enc.finish()]);
        }
        let st_after = gpu.stats_with_readback().expect("stats after");
        let rel_vol =
            (st_after.water_volume_m3 - st_before.water_volume_m3).abs() / st_before.water_volume_m3;
        assert!(
            rel_vol < 1.0e-4,
            "GPU crater flood volume drift {rel_vol} (before={}, after={})",
            st_before.water_volume_m3,
            st_after.water_volume_m3
        );
    }
}
