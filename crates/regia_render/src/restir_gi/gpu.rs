// SPDX-License-Identifier: MPL-2.0
//! Persistent GPU resources for ReSTIR GI. `prepare` sizes and binds, the caller uploads both
//! parameter blocks, and `encode` records into the frame's encoder without submitting or polling.
//! After the first frame at a size and with unchanged input objects, no GPU object is created.

use std::sync::{Arc, atomic::AtomicU8, atomic::Ordering};

use regia_core::glam::Mat4;

use super::{RestirGiAllocation, RestirGiAllocationKind, RestirGiError, RestirGiSettings, RestirGiWork};
use crate::TrackedDevice;
use crate::frame_work::counted::*;
use crate::gi_denoise::confidence::{MAX_CONFIDENCE_PASSES, confidence_cells};
use crate::gi_denoise::gpu::confidence_bytes;

/// Full module: ray-query extension declarations must precede every other declaration.
/// Uses global-buffer hit-attribute fetch (`rt_hit_attributes.wgsl`), requiring no `vertex_return`.
pub const SOURCE: &str = concat!(
    "enable wgpu_ray_query;\n",
    "enable f16;\n",
    include_str!("../../shaders/ddgi_common.wgsl"),
    "\n",
    include_str!("../../shaders/ddgi_sample.wgsl"),
    "\n",
    include_str!("../../shaders/rt_hit_attributes.wgsl"),
    "\n",
    include_str!("../../shaders/gi_confidence.wgsl"),
    "\n",
    include_str!("restir_gi.wgsl"),
);

const WORKGROUP: u32 = 8;
// Packed reservoir (ADR-10164): 15 32-bit words (60 B), omitting fields dead across pass
// boundaries (visible.w, object_hit.w, weight_sum, valid) and packing normals + radiance + M
// into four f16x2 words while keeping positions, object_hit and contribution W in f32.
const RESERVOIR_BYTES: u64 = 60;
// Persistent denoiser history (ADR-10164): f16 RGB + length, f32 moments + depth, f16x2 normal.
const DENOISE_HISTORY_BYTES: u64 = 24;
// Short luminance average of the change detector (ADR-16292), allocated only while it is on.
const SHORT_HISTORY_BYTES: u64 = 4;
// Word layout of Phase-2 denoiser scratch aliased onto `resources.temporal` (15 u32 words/px):
// ping (3) + pong (3) + acc (6) + anti-lag blocks (<= 1) <= 13 words/px <= 15 words/px.
const SCRATCH_PING_WORDS: u64 = 3;
const SCRATCH_PONG_WORDS: u64 = 3;
const SCRATCH_ACC_WORDS: u64 = 6;
const SCRATCH_WORDS_PER_PIXEL: u64 = RESERVOIR_BYTES / 4;
const PARAM_SLOTS: u64 = 1 + crate::gi_denoise::MAX_ATROUS_ITERATIONS as u64;
const STATS_BYTES: u64 = 13 * 4;
// History confidence adds the three retrace counters while it is on (ADR-16976).
const CONFIDENT_STATS_BYTES: u64 = STATS_BYTES + 3 * 4;
// One slot with the whole pass count for the passes around the filter, then one per filter pass.
const CONFIDENCE_SLOTS: u64 = 1 + MAX_CONFIDENCE_PASSES as u64;
const FLAG_HISTORY: u32 = 1;
const FLAG_TEMPORAL: u32 = 2;
const FLAG_VALIDATE: u32 = 4;
const FLAG_STORE_FIRST_PASS: u32 = 2;
const FLAG_CONFIDENCE: u32 = 4;
const MAP_PENDING: u8 = 0;
const MAP_DONE: u8 = 1;
const MAP_FAILED: u8 = 2;

const _: () = assert!(RESERVOIR_BYTES == 15 * 4);
const _: () = assert!(DENOISE_HISTORY_BYTES == 6 * 4);
// The anti-lag squares and the shortened-history marks take at most one word per pixel each.
const _: () =
    assert!(SCRATCH_PING_WORDS + SCRATCH_PONG_WORDS + SCRATCH_ACC_WORDS + 2 <= SCRATCH_WORDS_PER_PIXEL);
const _: () = assert!(PARAM_SLOTS >= 2);

// Buffer labels: the same constant names the created object and its memory-report row.
const L_PARAMS: &str = "restir gi params";
const L_DENOISE_PARAMS: &str = "restir gi denoise params";
const L_RESERVOIR_0: &str = "restir gi reservoir 0";
const L_RESERVOIR_1: &str = "restir gi reservoir 1";
const L_TEMPORAL: &str = "restir gi temporal";
const L_DENOISE_HISTORY: &str = "restir gi denoise history";
const L_SHORT_HISTORY: &str = "restir gi short history";
const L_CELLS: &str = "restir gi confidence cells";
const L_CONFIDENCE_PARAMS: &str = "restir gi confidence params";
const L_STATS: &str = "restir gi stats";
const L_STATS_READBACK: &str = "restir gi stats readback";

fn buffer_row(label: &'static str, buffer: &wgpu::Buffer, per_size: bool) -> RestirGiAllocation {
    RestirGiAllocation::new(label, RestirGiAllocationKind::Buffer, buffer.size(), per_size)
}

/// One frame's existing renderer resources.
#[derive(Clone, Copy)]
pub struct RestirGiInputs<'a> {
    /// Internal render width and height.
    pub size: (u32, u32),
    /// DDGI screen-lookup width and height (the composite's downsample target).
    pub screen_size: (u32, u32),
    /// Internal pixels per DDGI screen texel (1, 2 or 4).
    pub screen_step: u32,
    /// Linear view depth (`r`, 0 = sky).
    pub depth: &'a wgpu::TextureView,
    /// World normal in `xyz`.
    pub normal_roughness: &'a wgpu::TextureView,
    /// Previous UV minus current UV in `xy`.
    pub motion: &'a wgpu::TextureView,
    /// Single-sampled scene depth (standard 0..1, 1 = sky).
    pub scene_depth: &'a wgpu::TextureView,
    /// Inverse of the view-projection that drew `scene_depth`.
    pub world_from_clip: Mat4,
    /// Top-level structure built from the frame's casters.
    pub tlas: &'a wgpu::Tlas,
    /// Changes whenever `tlas` is recreated; keys the bind group.
    pub scene_epoch: u64,
    /// Existing probe uniform.
    pub ddgi_uniform: &'a wgpu::Buffer,
    /// Existing probe data, including the screen region this pass replaces.
    pub ddgi_data: &'a wgpu::Buffer,
    /// `HitMaterial` records indexed by each record's `material_index - 1`.
    pub materials: &'a wgpu::Buffer,
    /// Records in `materials`.
    pub material_count: u32,
    /// Per-instance [`crate::hwrt::RtHitRecord`] buffer indexed by `instance_custom_data - 1`.
    pub hit_records: &'a wgpu::Buffer,
    /// Global `u32` triangle index buffer for ray-hit attribute fetch.
    pub hit_indices: &'a wgpu::Buffer,
    /// Global `f32` vertex attribute buffer for ray-hit attribute fetch.
    pub hit_vertices: &'a wgpu::Buffer,
    /// Camera position.
    pub eye: [f32; 3],
    /// Longest path and visibility ray, world units.
    pub far: f32,
}

impl std::fmt::Debug for RestirGiInputs<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RestirGiInputs")
            .field("size", &self.size)
            .field("scene_epoch", &self.scene_epoch)
            .field("material_count", &self.material_count)
            .field("eye", &self.eye)
            .field("far", &self.far)
            .finish_non_exhaustive()
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
struct ParamsGpu {
    world_from_clip: [[f32; 4]; 4],
    size: [u32; 4],
    cfg: [u32; 4],
    tol: [f32; 4],
    ray: [f32; 4],
    validation: [f32; 4],
    eye: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
struct DenoiseParamsGpu {
    size: [u32; 4],
    temporal: [f32; 4],
    edge: [f32; 4],
    extra: [f32; 4],
    antilag: [f32; 4],
    offsets: [u32; 4],
    fast: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
struct ConfidenceParamsGpu {
    size: [u32; 4],
    grid: [f32; 4],
    tune: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
struct HitMaterialLayout {
    base_color: [f32; 4],
    emissive: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
struct PackedReservoirLayout {
    visible_x: f32,
    visible_y: f32,
    visible_z: f32,
    material_id: u32,
    hit_x: f32,
    hit_y: f32,
    hit_z: f32,
    contribution: f32,
    object_hit_x: f32,
    object_hit_y: f32,
    object_hit_z: f32,
    visible_normal: [u16; 2],
    hit_normal: [u16; 2],
    radiance_rg: [u16; 2],
    radiance_bm: [u16; 2],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
struct DenoiseHistoryLayout {
    color_rg: [u16; 2],
    color_b_len: [u16; 2],
    m1: f32,
    m2: f32,
    depth: f32,
    normal_oct: [u16; 2],
}

const _: () = assert!(size_of::<PackedReservoirLayout>() as u64 == RESERVOIR_BYTES);
const _: () = assert!(size_of::<DenoiseHistoryLayout>() as u64 == DENOISE_HISTORY_BYTES);

/// Shader-contract rows for `restir_gi.wgsl` (`RtHitRecord` is in `hwrt::hit_attr::contract_rows`
/// and `DdgiUniform` is in `ddgi::contract_rows`).
pub(crate) fn contract_rows() -> Vec<crate::ContractRow> {
    const FILE: &str = "restir_gi.wgsl";
    vec![
        crate::contract_row!(
            FILE,
            "RestirParams",
            ParamsGpu {
                world_from_clip,
                size,
                cfg,
                tol,
                ray,
                validation,
                eye
            }
        ),
        crate::contract_row!(
            FILE,
            "DenoiseParams",
            DenoiseParamsGpu {
                size,
                temporal,
                edge,
                extra,
                antilag,
                offsets,
                fast
            }
        ),
        crate::contract_row!(FILE, "ConfidenceParams", ConfidenceParamsGpu { size, grid, tune }),
        crate::contract_row!(FILE, "HitMaterial", HitMaterialLayout { base_color, emissive }),
        crate::contract_row!(
            FILE,
            "PackedReservoir",
            PackedReservoirLayout {
                visible_x,
                visible_y,
                visible_z,
                material_id,
                hit_x,
                hit_y,
                hit_z,
                contribution,
                object_hit_x,
                object_hit_y,
                object_hit_z,
                visible_normal,
                hit_normal,
                radiance_rg,
                radiance_bm
            }
        ),
        crate::contract_row!(
            FILE,
            "DenoiseHistory",
            DenoiseHistoryLayout {
                color_rg,
                color_b_len,
                m1,
                m2,
                depth,
                normal_oct
            }
        ),
    ]
}

struct Pipelines {
    restir_layout: wgpu::BindGroupLayout,
    phase2_layout: wgpu::BindGroupLayout,
    initial_temporal: wgpu::ComputePipeline,
    spatial: wgpu::ComputePipeline,
    resolve: wgpu::ComputePipeline,
    composite: wgpu::ComputePipeline,
    denoise_layout: wgpu::BindGroupLayout,
    reproject: wgpu::ComputePipeline,
    antilag: wgpu::ComputePipeline,
    temporal: wgpu::ComputePipeline,
    variance: wgpu::ComputePipeline,
    atrous: wgpu::ComputePipeline,
    store: wgpu::ComputePipeline,
}

/// The history-confidence passes (ADR-16976), compiled the first time the switch is on.
struct ConfidencePipelines {
    /// Group 0 of the retrace: the cells and their parameters. It leaves the history out, so the
    /// pass binds ten storage buffers and no more.
    retrace_layout: wgpu::BindGroupLayout,
    /// Group 0 of the cell passes: the denoiser history, the cells and their parameters.
    cells_layout: wgpu::BindGroupLayout,
    retrace: wgpu::ComputePipeline,
    init: wgpu::ComputePipeline,
    filter: wgpu::ComputePipeline,
}

#[derive(Clone, PartialEq)]
struct BindKey {
    generation: u64,
    depth: wgpu::TextureView,
    normal: wgpu::TextureView,
    motion: wgpu::TextureView,
    scene_depth: wgpu::TextureView,
    ddgi_uniform: wgpu::Buffer,
    ddgi_data: wgpu::Buffer,
    materials: wgpu::Buffer,
    hit_records: wgpu::Buffer,
    hit_indices: wgpu::Buffer,
    hit_vertices: wgpu::Buffer,
    scene_epoch: u64,
}

impl Resources {
    /// Every per-size buffer, in creation order (ADR-10164).
    fn allocations(&self, out: &mut Vec<RestirGiAllocation>) {
        out.extend(
            [
                (L_RESERVOIR_0, &self.reservoirs[0]),
                (L_RESERVOIR_1, &self.reservoirs[1]),
                (L_TEMPORAL, &self.temporal),
                (L_DENOISE_HISTORY, &self.denoise_history),
                (L_STATS, &self.stats),
                (L_STATS_READBACK, &self.stats_staging),
            ]
            .map(|(label, buffer)| buffer_row(label, buffer, true)),
        );
        if let Some(short) = &self.short_history {
            out.push(buffer_row(L_SHORT_HISTORY, short, true));
        }
        if let Some(confidence) = &self.confidence {
            out.push(buffer_row(L_CELLS, &confidence.cells, true));
            out.push(buffer_row(L_CONFIDENCE_PARAMS, &confidence.params, true));
        }
    }
}

struct RestirGroup {
    key: BindKey,
    group: wgpu::BindGroup,
    phase2: wgpu::BindGroup,
}

enum StatsReadback {
    Idle,
    Copied,
    Mapping(Arc<AtomicU8>),
}

struct Pending {
    parity: usize,
    size: (u32, u32),
    screen_size: (u32, u32),
    /// Columns and rows of history-confidence cells, on a frame that retraces.
    cells: Option<(u32, u32)>,
}

/// The buffers only a setting asks for. Off, neither exists.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Extras {
    /// Hold the short luminance average (ADR-16292).
    short_history: bool,
    /// Side of a history-confidence cell in pixels; 0 while that switch is off.
    cell_side: u32,
}

/// What history confidence holds while it is on (ADR-16976).
struct ConfidenceResources {
    cells: wgpu::Buffer,
    /// [`CONFIDENCE_SLOTS`] dynamic-offset slots.
    params: wgpu::Buffer,
}

/// The two bind groups of the confidence passes.
#[derive(Clone)]
struct ConfidenceGroups {
    retrace: wgpu::BindGroup,
    cells: wgpu::BindGroup,
}

struct Resources {
    extras: Extras,
    size: (u32, u32),
    reservoirs: [wgpu::Buffer; 2],
    temporal: wgpu::Buffer,
    denoise_history: wgpu::Buffer,
    /// Short luminance average (ADR-16292); `None` while the change detector is off.
    short_history: Option<wgpu::Buffer>,
    /// `None` while history confidence is off.
    confidence: Option<ConfidenceResources>,
    /// Built by the first frame that retraces.
    confidence_groups: Option<ConfidenceGroups>,
    stats: wgpu::Buffer,
    stats_staging: wgpu::Buffer,
    stats_state: StatsReadback,
    groups: [Option<RestirGroup>; 2],
    denoise_group: wgpu::BindGroup,
}

/// Persistent ReSTIR GI pipelines, reservoirs, denoiser history and asynchronous work readback.
pub struct RestirGiGpu {
    settings: RestirGiSettings,
    seed: u32,
    pipes: Pipelines,
    module: wgpu::ShaderModule,
    confidence_pipes: Option<ConfidencePipelines>,
    confidence_stride: u64,
    confidence_bytes: Vec<u8>,
    empty_group: wgpu::BindGroup,
    params: wgpu::Buffer,
    params_bytes: ParamsGpu,
    denoise_params: wgpu::Buffer,
    denoise_stride: u64,
    denoise_bytes: Vec<u8>,
    resources: Option<Resources>,
    pending: Option<Pending>,
    frame: u32,
    has_history: bool,
    work: Option<RestirGiWork>,
    total_work: RestirGiWork,
    resource_builds: u64,
    bind_group_builds: u64,
}

impl std::fmt::Debug for RestirGiGpu {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RestirGiGpu")
            .field("settings", &self.settings)
            .field("size", &self.resources.as_ref().map(|r| r.size))
            .field("frame", &self.frame)
            .field("has_history", &self.has_history)
            .field("work", &self.work)
            .finish_non_exhaustive()
    }
}

fn buffer_entry(binding: u32, ty: wgpu::BufferBindingType) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Buffer {
            ty,
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

fn storage(binding: u32, read_only: bool) -> wgpu::BindGroupLayoutEntry {
    buffer_entry(binding, wgpu::BufferBindingType::Storage { read_only })
}

fn texture(binding: u32, depth: bool) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Texture {
            sample_type: if depth {
                wgpu::TextureSampleType::Depth
            } else {
                wgpu::TextureSampleType::Float { filterable: false }
            },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    }
}

fn buf(binding: u32, buffer: &wgpu::Buffer) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: buffer.as_entire_binding(),
    }
}

fn view(binding: u32, texture: &wgpu::TextureView) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: wgpu::BindingResource::TextureView(texture),
    }
}

fn denoise_layout(device: &TrackedDevice) -> wgpu::BindGroupLayout {
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("restir gi denoise bgl"),
        entries: &[
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: true,
                    min_binding_size: wgpu::BufferSize::new(size_of::<DenoiseParamsGpu>() as u64),
                },
                count: None,
            },
            storage(1, false),
            storage(2, false),
            storage(3, false),
            storage(4, false),
            wgpu::BindGroupLayoutEntry {
                binding: 5,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: wgpu::BufferSize::new(size_of::<ConfidenceParamsGpu>() as u64),
                },
                count: None,
            },
        ],
    })
}

/// Bytes between two dynamic-offset slots of a `size`-byte uniform block.
fn uniform_stride(device: &TrackedDevice, size: usize) -> u64 {
    let align = u64::from(device.limits().min_uniform_buffer_offset_alignment).max(1);
    (size as u64).div_ceil(align) * align
}

/// The first `size` bytes of a slot in `buffer`; a dynamic offset selects the slot.
fn uniform_slot(binding: u32, buffer: &wgpu::Buffer, size: usize) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
            buffer,
            offset: 0,
            size: wgpu::BufferSize::new(size as u64),
        }),
    }
}

impl ConfidencePipelines {
    fn new(
        device: &TrackedDevice,
        module: &wgpu::ShaderModule,
        restir_layout: &wgpu::BindGroupLayout,
    ) -> Self {
        let _span = tracing::debug_span!("restir_gi_confidence_compile").entered();
        let slot = wgpu::BindGroupLayoutEntry {
            binding: 5,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: true,
                min_binding_size: wgpu::BufferSize::new(size_of::<ConfidenceParamsGpu>() as u64),
            },
            count: None,
        };
        let group_layout = |label: &str, entries: &[wgpu::BindGroupLayoutEntry]| {
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some(label),
                entries,
            })
        };
        let retrace_layout = group_layout("restir gi retrace bgl", &[storage(4, false), slot]);
        let cells_layout = group_layout(
            "restir gi confidence bgl",
            &[storage(1, false), storage(4, false), slot],
        );
        let pipe = |entry: &str, groups: &[Option<&wgpu::BindGroupLayout>]| {
            let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some(entry),
                bind_group_layouts: groups,
                immediate_size: 0,
            });
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(entry),
                layout: Some(&layout),
                module,
                entry_point: Some(entry),
                compilation_options: Default::default(),
                cache: crate::pipeline_cache::cache_for(device).as_deref(),
            })
        };
        let retrace = pipe("gi_retrace", &[Some(&retrace_layout), Some(restir_layout)]);
        let init = pipe("confidence_init", &[Some(&cells_layout)]);
        let filter = pipe("confidence_filter", &[Some(&cells_layout)]);
        Self {
            retrace_layout,
            cells_layout,
            retrace,
            init,
            filter,
        }
    }

    fn groups(
        &self,
        device: &TrackedDevice,
        history: &wgpu::Buffer,
        confidence: &ConfidenceResources,
    ) -> ConfidenceGroups {
        let slot = || uniform_slot(5, &confidence.params, size_of::<ConfidenceParamsGpu>());
        ConfidenceGroups {
            retrace: device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("restir gi retrace"),
                layout: &self.retrace_layout,
                entries: &[buf(4, &confidence.cells), slot()],
            }),
            cells: device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("restir gi confidence"),
                layout: &self.cells_layout,
                entries: &[buf(1, history), buf(4, &confidence.cells), slot()],
            }),
        }
    }
}

impl RestirGiGpu {
    /// Compiles every pass on a ray-query device with `SHADER_F16` (no `vertex_return` required).
    ///
    /// # Errors
    /// [`RestirGiError::InvalidSetting`] or [`RestirGiError::Unsupported`].
    pub fn new(device: &TrackedDevice, settings: RestirGiSettings, seed: u32) -> Result<Self, RestirGiError> {
        settings.validate()?;
        let features = device.features();
        if !features.contains(wgpu::Features::EXPERIMENTAL_RAY_QUERY) {
            return Err(RestirGiError::Unsupported("EXPERIMENTAL_RAY_QUERY"));
        }
        if !features.contains(wgpu::Features::SHADER_F16) {
            return Err(RestirGiError::Unsupported("SHADER_F16"));
        }
        let _span = tracing::debug_span!("restir_gi_compile").entered();
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("restir gi"),
            source: crate::wgsl_source(SOURCE),
        });
        let empty_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("restir gi empty bgl"),
            entries: &[],
        });
        let denoise_layout = denoise_layout(device);
        let restir_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("restir gi bgl"),
            entries: &[
                buffer_entry(0, wgpu::BufferBindingType::Uniform),
                texture(1, false),
                texture(2, false),
                texture(3, false),
                texture(4, true),
                wgpu::BindGroupLayoutEntry {
                    binding: 5,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::AccelerationStructure { vertex_return: false },
                    count: None,
                },
                buffer_entry(6, wgpu::BufferBindingType::Uniform),
                storage(7, false),
                storage(8, true),
                storage(9, false),
                storage(10, false),
                storage(11, false),
                storage(12, false),
                storage(14, true),
                storage(15, true),
                storage(16, true),
            ],
        });
        let restir_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("restir gi"),
            bind_group_layouts: &[Some(&empty_bgl), Some(&restir_layout)],
            immediate_size: 0,
        });
        let phase2_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("restir gi phase2 bgl"),
            entries: &[
                buffer_entry(0, wgpu::BufferBindingType::Uniform),
                texture(1, false),
                texture(2, false),
                texture(3, false),
                texture(4, true),
                buffer_entry(6, wgpu::BufferBindingType::Uniform),
                storage(7, false),
                storage(11, false),
            ],
        });
        let phase2_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("restir gi phase2"),
            bind_group_layouts: &[Some(&denoise_layout), Some(&phase2_layout)],
            immediate_size: 0,
        });
        let restir_pipe = |entry: &str| {
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(entry),
                layout: Some(&restir_pipeline_layout),
                module: &module,
                entry_point: Some(entry),
                compilation_options: Default::default(),
                cache: crate::pipeline_cache::cache_for(device).as_deref(),
            })
        };
        let phase2_pipe = |entry: &str| {
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(entry),
                layout: Some(&phase2_pipeline_layout),
                module: &module,
                entry_point: Some(entry),
                compilation_options: Default::default(),
                cache: crate::pipeline_cache::cache_for(device).as_deref(),
            })
        };
        let pipes = Pipelines {
            restir_layout,
            phase2_layout,
            initial_temporal: restir_pipe("gi_initial_temporal"),
            spatial: restir_pipe("gi_spatial"),
            resolve: phase2_pipe("gi_resolve"),
            composite: phase2_pipe("gi_composite"),
            denoise_layout,
            reproject: phase2_pipe("reproject"),
            antilag: phase2_pipe("antilag"),
            temporal: phase2_pipe("temporal"),
            variance: phase2_pipe("variance"),
            atrous: phase2_pipe("atrous"),
            store: phase2_pipe("store_history"),
        };
        let empty_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("restir gi empty group"),
            layout: &empty_bgl,
            entries: &[],
        });
        let params = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(L_PARAMS),
            size: size_of::<ParamsGpu>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let denoise_stride = uniform_stride(device, size_of::<DenoiseParamsGpu>());
        let denoise_params = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(L_DENOISE_PARAMS),
            size: denoise_stride * PARAM_SLOTS,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Ok(Self {
            settings,
            seed,
            pipes,
            module,
            confidence_pipes: None,
            confidence_stride: uniform_stride(device, size_of::<ConfidenceParamsGpu>()),
            confidence_bytes: Vec::new(),
            empty_group,
            params,
            params_bytes: ParamsGpu::default(),
            denoise_params,
            denoise_stride,
            denoise_bytes: vec![0; (denoise_stride * PARAM_SLOTS) as usize],
            resources: None,
            pending: None,
            frame: 0,
            has_history: false,
            work: None,
            total_work: RestirGiWork::default(),
            resource_builds: 0,
            bind_group_builds: 0,
        })
    }

    /// Settings in use.
    #[must_use]
    pub fn settings(&self) -> &RestirGiSettings {
        &self.settings
    }

    /// Replaces settings and drops reservoir and denoiser history.
    ///
    /// # Errors
    /// [`RestirGiError::InvalidSetting`]; the old settings stay.
    pub fn set_settings(&mut self, settings: RestirGiSettings) -> Result<(), RestirGiError> {
        settings.validate()?;
        self.settings = settings;
        self.reset_history();
        Ok(())
    }

    /// Drops reservoir and denoiser history (a camera cut, resize or scene restart).
    pub fn reset_history(&mut self) {
        self.has_history = false;
        self.work = None;
    }

    /// Frames encoded.
    #[must_use]
    pub fn frames(&self) -> u32 {
        self.frame
    }

    /// Whether the next frame can reproject the previous reservoirs and denoiser history.
    #[must_use]
    pub fn has_history(&self) -> bool {
        self.has_history
    }

    /// Latest completed asynchronous counters (`None` before the first readback or after a reset).
    #[must_use]
    pub fn work(&self) -> Option<RestirGiWork> {
        self.work
    }

    /// Sum of every completed readback's counters.
    #[must_use]
    pub fn total_work(&self) -> RestirGiWork {
        self.total_work
    }

    /// Times per-size resources were rebuilt.
    #[must_use]
    pub fn resource_builds(&self) -> u64 {
        self.resource_builds
    }

    /// Current/history reservoir roles and temporal scratch allocation, plus resource generation.
    pub(crate) fn graph_buffers(&self) -> ([u64; 3], u64) {
        let sizes = self.resources.as_ref().map_or([0; 3], |r| {
            [r.reservoirs[0].size(), r.reservoirs[1].size(), r.temporal.size()]
        });
        (sizes, self.resource_builds)
    }

    /// Appends every buffer this sampler created and still holds: the two fixed parameter
    /// buffers, then the per-size buffers once a frame was prepared (ADR-10164): six, one more
    /// while the change detector is on (ADR-16292) and two more while history confidence is on
    /// (ADR-16976).
    pub fn allocations(&self, out: &mut Vec<RestirGiAllocation>) {
        out.extend(
            [(L_PARAMS, &self.params), (L_DENOISE_PARAMS, &self.denoise_params)]
                .map(|(label, buffer)| buffer_row(label, buffer, false)),
        );
        if let Some(resources) = self.resources.as_ref() {
            resources.allocations(out);
        }
    }

    /// Bind groups built for input/resource changes.
    #[must_use]
    pub fn bind_group_builds(&self) -> u64 {
        self.bind_group_builds
    }

    /// Approximate bytes held at `width × height`, excluding external TLAS/probe/material resources.
    /// Three packed 60 B reservoirs (with `temporal` reused as Phase-2 denoiser scratch) plus
    /// 24 B persistent denoiser history = 204 B/px. The change detector (`denoise.fast_frames`
    /// above 0, off by default) holds 4 B/px more, and history confidence (`denoise.confidence`,
    /// off by default) 48 bytes per cell and its small parameter block. The exact list of live objects is
    /// [`Self::allocations`].
    #[must_use]
    pub fn bytes_at(width: u32, height: u32) -> u64 {
        let pixels = u64::from(width) * u64::from(height);
        pixels * (3 * RESERVOIR_BYTES + DENOISE_HISTORY_BYTES)
    }

    /// Builds the per-size buffers for `size` unless they are already that size and the settings
    /// ask for the same optional buffers; a rebuild
    /// drops reservoir and denoiser history. Returns whether it rebuilt. [`Self::prepare`]
    /// calls this.
    pub(crate) fn ensure_size(&mut self, device: &TrackedDevice, size: (u32, u32)) -> bool {
        let denoise = &self.settings.denoise;
        let extras = Extras {
            short_history: denoise.fast_frames > 0.0,
            cell_side: if denoise.confidence {
                denoise.confidence_divisor
            } else {
                0
            },
        };
        let rebuilt = Self::ensure_resources(
            device,
            size,
            extras,
            &mut self.resources,
            &mut self.resource_builds,
            &self.pipes.denoise_layout,
            &self.denoise_params,
        );
        if rebuilt {
            self.has_history = false;
            self.work = None;
        }
        rebuilt
    }

    /// Binds and fills this frame's parameter blocks. Nothing is submitted.
    ///
    /// # Errors
    /// [`RestirGiError::BadInput`] for an empty frame or invalid ray distance.
    pub fn prepare(
        &mut self,
        device: &TrackedDevice,
        inputs: &RestirGiInputs<'_>,
    ) -> Result<(), RestirGiError> {
        let _span = tracing::trace_span!("restir_gi_prepare").entered();
        if inputs.size.0 == 0
            || inputs.size.1 == 0
            || inputs.screen_size.0 == 0
            || inputs.screen_size.1 == 0
            || !matches!(inputs.screen_step, 1 | 2 | 4)
        {
            return Err(RestirGiError::BadInput("the lookup is empty".into()));
        }
        if !(inputs.far.is_finite() && inputs.far > 0.0) {
            return Err(RestirGiError::BadInput(
                "far must be finite and above zero".into(),
            ));
        }
        let pixels = u64::from(inputs.size.0) * u64::from(inputs.size.1);
        if pixels.saturating_mul(SCRATCH_WORDS_PER_PIXEL) > u64::from(u32::MAX) {
            return Err(RestirGiError::BadInput(
                "frame exceeds denoiser scratch index capacity".into(),
            ));
        }
        self.ensure_size(device, inputs.size);
        let parity = self.frame as usize & 1;
        let key = BindKey {
            generation: self.resource_builds,
            depth: inputs.depth.clone(),
            normal: inputs.normal_roughness.clone(),
            motion: inputs.motion.clone(),
            scene_depth: inputs.scene_depth.clone(),
            ddgi_uniform: inputs.ddgi_uniform.clone(),
            ddgi_data: inputs.ddgi_data.clone(),
            materials: inputs.materials.clone(),
            hit_records: inputs.hit_records.clone(),
            hit_indices: inputs.hit_indices.clone(),
            hit_vertices: inputs.hit_vertices.clone(),
            scene_epoch: inputs.scene_epoch,
        };
        let resources = self
            .resources
            .as_mut()
            .ok_or_else(|| RestirGiError::BadInput("resources were not created".into()))?;
        if resources.groups[parity].as_ref().is_none_or(|g| g.key != key) {
            let (group, phase2) = Self::build_restir_group(
                device,
                &self.pipes.restir_layout,
                &self.pipes.phase2_layout,
                &self.params,
                inputs,
                resources,
                parity,
            );
            resources.groups[parity] = Some(RestirGroup { key, group, phase2 });
            self.bind_group_builds += 2;
        }
        // The retrace needs a previous frame: its reservoirs and the denoiser's history.
        let mut cells = None;
        if let Some(confidence) = resources.confidence.as_ref().filter(|_| self.has_history) {
            let pipes = self.confidence_pipes.get_or_insert_with(|| {
                ConfidencePipelines::new(device, &self.module, &self.pipes.restir_layout)
            });
            if resources.confidence_groups.is_none() {
                resources.confidence_groups =
                    Some(pipes.groups(device, &resources.denoise_history, confidence));
                self.bind_group_builds += 2;
            }
            let side = resources.extras.cell_side;
            cells = Some(confidence_cells(inputs.size.0, inputs.size.1, side));
        }
        let validate_now = self.settings.validation_interval > 0
            && self.frame.is_multiple_of(self.settings.validation_interval);
        let mut flags = 0;
        if self.has_history {
            flags |= FLAG_HISTORY;
        }
        if self.settings.temporal {
            flags |= FLAG_TEMPORAL;
        }
        if validate_now {
            flags |= FLAG_VALIDATE;
        }
        // TEMPORARY diagnostic: REGIA_GI_DEBUG_SURFACE_LOOKUP=1 makes gi_resolve write the
        // surface-point probe lookup instead of the reservoir estimate.
        self.params_bytes = ParamsGpu {
            world_from_clip: inputs.world_from_clip.to_cols_array_2d(),
            size: [inputs.size.0, inputs.size.1, self.settings.spatial_taps, flags],
            cfg: [
                self.frame,
                self.settings.validation_interval,
                self.seed,
                inputs.material_count,
            ],
            tol: [
                self.settings.history_cap,
                self.settings.spatial_cap,
                self.settings.depth_tolerance,
                self.settings.normal_tolerance,
            ],
            ray: [
                self.settings.ray_offset_m,
                self.settings.ray_offset_per_m,
                inputs.far,
                self.settings.spatial_radius_px,
            ],
            validation: [
                self.settings.validation_luminance_tolerance,
                inputs.screen_step as f32,
                inputs.screen_size.0 as f32,
                inputs.screen_size.1 as f32,
            ],
            eye: [inputs.eye[0], inputs.eye[1], inputs.eye[2], 0.0],
        };
        self.fill_denoise_params(inputs.size, cells.is_some());
        self.fill_confidence_params(inputs.size, cells);
        self.pending = Some(Pending {
            parity,
            size: inputs.size,
            screen_size: inputs.screen_size,
            cells,
        });
        Ok(())
    }

    /// ReSTIR parameter buffer and bytes for the caller's queue/staging upload.
    #[must_use]
    pub fn params_upload(&self) -> (&wgpu::Buffer, &[u8]) {
        (&self.params, bytemuck::bytes_of(&self.params_bytes))
    }

    /// Denoiser parameter buffer and all dynamic-offset slots for the caller's upload.
    #[must_use]
    pub fn denoise_params_upload(&self) -> (&wgpu::Buffer, &[u8]) {
        (&self.denoise_params, &self.denoise_bytes)
    }

    /// History-confidence parameter buffer and all dynamic-offset slots for the caller's upload;
    /// `None` on a frame that runs without confidence.
    #[must_use]
    pub fn confidence_params_upload(&self) -> Option<(&wgpu::Buffer, &[u8])> {
        self.pending.as_ref()?.cells?;
        let confidence = self.resources.as_ref()?.confidence.as_ref()?;
        Some((&confidence.params, &self.confidence_bytes))
    }

    /// Records the history-confidence passes (while on), initial/temporal/spatial reuse,
    /// denoising and DDGI-screen composition.
    pub fn encode(&mut self, encoder: &mut wgpu::CommandEncoder) {
        self.encode_stamped(encoder, |_, _| {});
    }

    /// [`Self::encode`], calling `stamp` at the dispatch boundaries of [`super::stamps`] inside the
    /// compute passes.
    pub(crate) fn encode_stamped(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        stamp: impl Fn(&mut wgpu::ComputePass<'_>, u32),
    ) {
        use super::stamps;

        let Some(Pending {
            parity,
            size,
            screen_size,
            cells,
        }) = self.pending.take()
        else {
            return;
        };
        let _span = tracing::info_span!("restir_gi").entered();
        let _crumb = crate::breadcrumbs::frame_pass("restir_gi");
        let Some(resources) = self.resources.as_mut() else {
            return;
        };
        if let Some(work) = step_stats_readback(resources, encoder) {
            self.total_work.accumulate(work);
            self.work = Some(work);
        }
        encoder.clear_buffer(&resources.stats, 0, None);
        let Some((restir_group, phase2_group)) = resources.groups[parity]
            .as_ref()
            .map(|g| (g.group.clone(), g.phase2.clone()))
        else {
            return;
        };
        let denoise_group = resources.denoise_group.clone();
        let groups = (size.0.div_ceil(WORKGROUP), size.1.div_ceil(WORKGROUP));
        let iterations = self.settings.denoise.atrous_iterations;
        let store_first = self.settings.denoise.history_from_first_pass && iterations > 0;
        let slot_offset = |slot: u32| (u64::from(slot) * self.denoise_stride) as u32;
        let confidence = cells
            .zip(self.confidence_pipes.as_ref())
            .zip(resources.confidence_groups.clone());
        // Phase 1: ReSTIR initial/temporal/spatial resampling (`resources.temporal` is `gi_temporal`).
        {
            let mut pass = encoder.counted_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("restir gi"),
                timestamp_writes: None,
            });
            if let Some(((cells, pipes), confidence)) = confidence {
                // The previous frame's samples, traced again before this frame replaces them, and
                // the cells filtered from them on the previous frame's guide.
                let slot = |k: u32| (u64::from(k) * self.confidence_stride) as u32;
                let cells = (cells.0.div_ceil(WORKGROUP), cells.1.div_ceil(WORKGROUP));
                pass.counted_set_bind_group(0, &confidence.retrace, &[slot(0)]);
                pass.counted_set_bind_group(1, &restir_group, &[]);
                pass.counted_set_pipeline(&pipes.retrace);
                stamp(&mut pass, stamps::RETRACE);
                pass.counted_dispatch(cells.0, cells.1, 1);
                stamp(&mut pass, stamps::RETRACE + 1);
                pass.counted_set_bind_group(0, &confidence.cells, &[slot(0)]);
                pass.counted_set_pipeline(&pipes.init);
                stamp(&mut pass, stamps::INIT);
                pass.counted_dispatch(cells.0, cells.1, 1);
                stamp(&mut pass, stamps::FILTER);
                pass.counted_set_pipeline(&pipes.filter);
                for k in 0..self.settings.denoise.confidence_passes {
                    pass.counted_set_bind_group(0, &confidence.cells, &[slot(k + 1)]);
                    pass.counted_dispatch(cells.0, cells.1, 1);
                    stamp(&mut pass, stamps::FILTER + k + 1);
                }
            }
            pass.counted_set_bind_group(0, &self.empty_group, &[]);
            pass.counted_set_bind_group(1, &restir_group, &[]);
            pass.counted_set_pipeline(&self.pipes.initial_temporal);
            pass.counted_dispatch(groups.0, groups.1, 1);
            pass.counted_set_pipeline(&self.pipes.spatial);
            pass.counted_dispatch(groups.0, groups.1, 1);
        }
        // Phase 2: resolve, SVGF + à-trous denoise and composite (`resources.temporal` is reused
        // as `gi_scratch` in group 0 after Phase 1 ends; `phase2_group` omits binding 10).
        {
            let mut pass = encoder.counted_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("restir gi denoise"),
                timestamp_writes: None,
            });
            pass.counted_set_bind_group(0, &denoise_group, &[slot_offset(0)]);
            pass.counted_set_bind_group(1, &phase2_group, &[]);
            pass.counted_set_pipeline(&self.pipes.resolve);
            pass.counted_dispatch(groups.0, groups.1, 1);
            pass.counted_set_pipeline(&self.pipes.reproject);
            pass.counted_dispatch(groups.0, groups.1, 1);
            pass.counted_set_pipeline(&self.pipes.antilag);
            let side = self.settings.denoise.antilag_block;
            pass.counted_dispatch(
                size.0.div_ceil(side).div_ceil(WORKGROUP),
                size.1.div_ceil(side).div_ceil(WORKGROUP),
                1,
            );
            pass.counted_set_pipeline(&self.pipes.temporal);
            stamp(&mut pass, stamps::TEMPORAL);
            pass.counted_dispatch(groups.0, groups.1, 1);
            stamp(&mut pass, stamps::TEMPORAL + 1);
            pass.counted_set_pipeline(&self.pipes.variance);
            pass.counted_dispatch(groups.0, groups.1, 1);
            pass.counted_set_pipeline(&self.pipes.atrous);
            for k in 0..iterations {
                pass.counted_set_bind_group(0, &denoise_group, &[slot_offset(k + 1)]);
                pass.counted_dispatch(groups.0, groups.1, 1);
                if k == 0 && store_first {
                    pass.counted_set_bind_group(0, &denoise_group, &[slot_offset(0)]);
                    pass.counted_set_pipeline(&self.pipes.store);
                    pass.counted_dispatch(groups.0, groups.1, 1);
                    pass.counted_set_pipeline(&self.pipes.atrous);
                }
            }
            if !store_first {
                pass.counted_set_bind_group(0, &denoise_group, &[slot_offset(0)]);
                pass.counted_set_pipeline(&self.pipes.store);
                pass.counted_dispatch(groups.0, groups.1, 1);
            }
            let result_slot = if iterations.is_multiple_of(2) { 1 } else { 0 };
            pass.counted_set_bind_group(0, &denoise_group, &[slot_offset(result_slot)]);
            pass.counted_set_pipeline(&self.pipes.composite);
            pass.counted_dispatch(
                screen_size.0.div_ceil(WORKGROUP),
                screen_size.1.div_ceil(WORKGROUP),
                1,
            );
        }
        self.frame = self.frame.wrapping_add(1);
        self.has_history = true;
    }

    /// Fills every slot of the confidence parameters for `cells` columns and rows; nothing on a
    /// frame without them.
    fn fill_confidence_params(&mut self, size: (u32, u32), cells: Option<(u32, u32)>) {
        let Some((cols, rows)) = cells else {
            return;
        };
        let settings = &self.settings.denoise;
        self.confidence_bytes
            .resize((self.confidence_stride * CONFIDENCE_SLOTS) as usize, 0);
        for slot in 0..CONFIDENCE_SLOTS {
            let done = match slot {
                0 => settings.confidence_passes,
                k => k as u32 - 1,
            };
            let params = ConfidenceParamsGpu {
                size: [size.0, size.1, 0, 0],
                grid: [
                    settings.confidence_divisor as f32,
                    cols as f32,
                    rows as f32,
                    done as f32,
                ],
                tune: [
                    settings.depth_tolerance,
                    settings.normal_tolerance,
                    settings.confidence_sensitivity,
                    0.0,
                ],
            };
            let start = (slot * self.confidence_stride) as usize;
            self.confidence_bytes[start..start + size_of::<ConfidenceParamsGpu>()]
                .copy_from_slice(bytemuck::bytes_of(&params));
        }
    }

    /// `confident` says the cells hold this frame's history confidence when `temporal` runs.
    fn fill_denoise_params(&mut self, size: (u32, u32), confident: bool) {
        let settings = &self.settings.denoise;
        let stride = self.denoise_stride;
        let pixels = u64::from(size.0) * u64::from(size.1);
        let off_ping = 0u32;
        let off_pong = (SCRATCH_PING_WORDS * pixels) as u32;
        let off_acc = ((SCRATCH_PING_WORDS + SCRATCH_PONG_WORDS) * pixels) as u32;
        let off_blocks = ((SCRATCH_PING_WORDS + SCRATCH_PONG_WORDS + SCRATCH_ACC_WORDS) * pixels) as u32;
        let make = |slot: u32| {
            let mut flags = 0;
            if self.has_history {
                flags |= FLAG_HISTORY;
            }
            if settings.history_from_first_pass && settings.atrous_iterations > 0 {
                flags |= FLAG_STORE_FIRST_PASS;
            }
            if confident {
                flags |= FLAG_CONFIDENCE;
            }
            // Even slots (0, 2, 4, ...) read from pong and write to ping; odd slots (1, 3, ...)
            // read from ping and write to pong.
            let offsets = if slot.is_multiple_of(2) {
                [off_pong, off_ping, off_acc, off_blocks]
            } else {
                [off_ping, off_pong, off_acc, off_blocks]
            };
            DenoiseParamsGpu {
                size: [size.0, size.1, 1 << slot, flags],
                temporal: [
                    settings.alpha_color,
                    settings.alpha_moments,
                    settings.max_history,
                    settings.depth_tolerance,
                ],
                edge: [
                    settings.normal_tolerance,
                    settings.sigma_depth,
                    settings.depth_epsilon,
                    settings.sigma_normal,
                ],
                extra: [
                    settings.sigma_luminance,
                    settings.spatial_variance_frames,
                    settings.variance_radius as f32,
                    0.0,
                ],
                antilag: [
                    settings.antilag_sigma,
                    settings.antilag_block as f32,
                    size.0.div_ceil(settings.antilag_block) as f32,
                    size.1.div_ceil(settings.antilag_block) as f32,
                ],
                offsets,
                fast: [
                    settings.fast_frames,
                    settings.fast_band,
                    settings.fast_floor,
                    settings.fast_restart,
                ],
            }
        };
        for slot in 0..PARAM_SLOTS {
            let params = make(slot as u32);
            let start = (slot * stride) as usize;
            self.denoise_bytes[start..start + size_of::<DenoiseParamsGpu>()]
                .copy_from_slice(bytemuck::bytes_of(&params));
        }
    }

    /// Replaces the entire per-size owner, including both parity groups. Kept independent
    /// of ray-query pipelines so the ownership contract can also be tested on lavapipe.
    fn ensure_resources(
        device: &TrackedDevice,
        size: (u32, u32),
        extras: Extras,
        resources: &mut Option<Resources>,
        generation: &mut u64,
        layout: &wgpu::BindGroupLayout,
        params: &wgpu::Buffer,
    ) -> bool {
        if resources
            .as_ref()
            .is_some_and(|r| r.size == size && r.extras == extras)
        {
            return false;
        }
        // Release the previous resolution's buffers before allocating the new set.
        *resources = None;
        *resources = Some(Self::build_resources(device, size, extras, layout, params));
        *generation += 1;
        true
    }

    fn build_resources(
        device: &TrackedDevice,
        size: (u32, u32),
        extras: Extras,
        layout: &wgpu::BindGroupLayout,
        params: &wgpu::Buffer,
    ) -> Resources {
        let pixels = u64::from(size.0) * u64::from(size.1);
        let buffer = |label: &str, bytes_per_pixel: u64, extra: wgpu::BufferUsages| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: (pixels * bytes_per_pixel).max(16),
                usage: wgpu::BufferUsages::STORAGE | extra,
                mapped_at_creation: false,
            })
        };
        let reservoirs = [
            buffer(L_RESERVOIR_0, RESERVOIR_BYTES, wgpu::BufferUsages::empty()),
            buffer(L_RESERVOIR_1, RESERVOIR_BYTES, wgpu::BufferUsages::empty()),
        ];
        let temporal = buffer(L_TEMPORAL, RESERVOIR_BYTES, wgpu::BufferUsages::empty());
        let history = buffer(
            L_DENOISE_HISTORY,
            DENOISE_HISTORY_BYTES,
            wgpu::BufferUsages::empty(),
        );
        let short_history = extras
            .short_history
            .then(|| buffer(L_SHORT_HISTORY, SHORT_HISTORY_BYTES, wgpu::BufferUsages::empty()));
        let confidence = (extras.cell_side > 0).then(|| ConfidenceResources {
            cells: device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(L_CELLS),
                size: confidence_bytes(size.0, size.1, extras.cell_side).max(16),
                usage: wgpu::BufferUsages::STORAGE,
                mapped_at_creation: false,
            }),
            params: device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(L_CONFIDENCE_PARAMS),
                size: uniform_stride(device, size_of::<ConfidenceParamsGpu>()) * CONFIDENCE_SLOTS,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }),
        });
        let stats_bytes = if confidence.is_some() {
            CONFIDENT_STATS_BYTES
        } else {
            STATS_BYTES
        };
        let stats = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(L_STATS),
            size: stats_bytes,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let stats_staging = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(L_STATS_READBACK),
            size: stats_bytes,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let denoise_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("restir gi denoise"),
            layout,
            entries: &[
                uniform_slot(0, params, size_of::<DenoiseParamsGpu>()),
                buf(1, &history),
                buf(2, &temporal),
                buf(3, short_history.as_ref().unwrap_or(&history)),
                buf(4, confidence.as_ref().map_or(&history, |c| &c.cells)),
                uniform_slot(
                    5,
                    confidence.as_ref().map_or(params, |c| &c.params),
                    size_of::<ConfidenceParamsGpu>(),
                ),
            ],
        });
        Resources {
            extras,
            size,
            reservoirs,
            temporal,
            denoise_history: history,
            short_history,
            confidence,
            confidence_groups: None,
            stats,
            stats_staging,
            stats_state: StatsReadback::Idle,
            groups: [None, None],
            denoise_group,
        }
    }

    fn build_restir_group(
        device: &TrackedDevice,
        layout: &wgpu::BindGroupLayout,
        phase2_layout: &wgpu::BindGroupLayout,
        params: &wgpu::Buffer,
        inputs: &RestirGiInputs<'_>,
        resources: &Resources,
        parity: usize,
    ) -> (wgpu::BindGroup, wgpu::BindGroup) {
        let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("restir gi"),
            layout,
            entries: &[
                buf(0, params),
                view(1, inputs.depth),
                view(2, inputs.normal_roughness),
                view(3, inputs.motion),
                view(4, inputs.scene_depth),
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: inputs.tlas.as_binding(),
                },
                buf(6, inputs.ddgi_uniform),
                buf(7, inputs.ddgi_data),
                buf(8, inputs.materials),
                buf(9, &resources.reservoirs[parity ^ 1]),
                buf(10, &resources.temporal),
                buf(11, &resources.reservoirs[parity]),
                buf(12, &resources.stats),
                buf(14, inputs.hit_records),
                buf(15, inputs.hit_indices),
                buf(16, inputs.hit_vertices),
            ],
        });
        let phase2 = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("restir gi phase2"),
            layout: phase2_layout,
            entries: &[
                buf(0, params),
                view(1, inputs.depth),
                view(2, inputs.normal_roughness),
                view(3, inputs.motion),
                view(4, inputs.scene_depth),
                buf(6, inputs.ddgi_uniform),
                buf(7, inputs.ddgi_data),
                buf(11, &resources.reservoirs[parity]),
            ],
        });
        (group, phase2)
    }
}

fn step_stats_readback(
    resources: &mut Resources,
    encoder: &mut wgpu::CommandEncoder,
) -> Option<RestirGiWork> {
    let mut out = None;
    if let StatsReadback::Mapping(flag) = &resources.stats_state {
        match flag.load(Ordering::Acquire) {
            MAP_PENDING => return None,
            MAP_DONE => {
                if let Ok(view) = resources.stats_staging.slice(..).get_mapped_range() {
                    let bytes: &[u8] = &view;
                    let words: Vec<u32> = bytemuck::pod_collect_to_vec(bytes);
                    if let &[
                        rays,
                        initial,
                        shadow,
                        visibility,
                        temporal,
                        spatial,
                        history,
                        validation,
                        initial_hits,
                        sky_samples,
                        sun_visible,
                        probe_lum_sum,
                        motion_rejections,
                        ref retrace @ ..,
                    ] = words.as_slice()
                    {
                        // The retrace counters are there only while history confidence is on.
                        let retrace = |k: usize| u64::from(retrace.get(k).copied().unwrap_or(0));
                        out = Some(RestirGiWork {
                            rays: u64::from(rays),
                            initial_rays: u64::from(initial),
                            shadow_rays: u64::from(shadow),
                            visibility_rays: u64::from(visibility),
                            temporal_reused: u64::from(temporal),
                            spatial_reused: u64::from(spatial),
                            history_rejections: u64::from(history),
                            validation_rejections: u64::from(validation),
                            initial_hits: u64::from(initial_hits),
                            sky_samples: u64::from(sky_samples),
                            sun_visible: u64::from(sun_visible),
                            probe_lum_sum: u64::from(probe_lum_sum),
                            motion_rejections: u64::from(motion_rejections),
                            retrace_rays: retrace(0),
                            retrace_samples: retrace(1),
                            retrace_changed: retrace(2),
                        });
                    }
                }
                resources.stats_staging.unmap();
            }
            _ => {}
        }
        resources.stats_state = StatsReadback::Idle;
    }
    match resources.stats_state {
        StatsReadback::Idle => {
            encoder.copy_buffer_to_buffer(
                &resources.stats,
                0,
                &resources.stats_staging,
                0,
                resources.stats.size(),
            );
            resources.stats_state = StatsReadback::Copied;
        }
        StatsReadback::Copied => {
            let flag = Arc::new(AtomicU8::new(MAP_PENDING));
            let done = flag.clone();
            resources
                .stats_staging
                .slice(..)
                .map_async(wgpu::MapMode::Read, move |r| {
                    done.store(if r.is_ok() { MAP_DONE } else { MAP_FAILED }, Ordering::Release);
                });
            resources.stats_state = StatsReadback::Mapping(flag);
        }
        StatsReadback::Mapping(_) => {}
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graph_buffers_gi_resize_releases_all_owned_groups_without_ray_query() {
        let device = crate::test_device();
        let d = device.tracked();
        let layout = denoise_layout(&d);
        let params = d.create_buffer(&wgpu::BufferDescriptor {
            label: Some("GI lifetime test parameters"),
            size: 256,
            usage: wgpu::BufferUsages::UNIFORM,
            mapped_at_creation: false,
        });
        let mut resources = None;
        let mut generation = 0;
        assert!(RestirGiGpu::ensure_resources(
            &d,
            (4, 4),
            Extras::default(),
            &mut resources,
            &mut generation,
            &layout,
            &params
        ));
        assert_eq!(generation, 1);
        let r = resources.as_mut().expect("buffer audit");
        let old_pair = r.reservoirs.clone();
        let old_temporal = r.temporal.clone();
        let old_denoise = r.denoise_group.clone();
        let texture = d.create_texture(&wgpu::TextureDescriptor {
            label: Some("GI lifetime test key"),
            size: wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba32Float,
            usage: wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let view = texture.create_view(&Default::default());
        // Actual groups referencing all three reservoir buffers, stored in the production
        // owner. No TLAS or ray shader is needed to test their lifetime on software Vulkan.
        let probe_layout = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("GI reservoir lifetime probe"),
            entries: &[storage(0, true), storage(1, true), storage(2, true)],
        });
        r.groups = std::array::from_fn(|parity| {
            let group = d.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("GI reservoir lifetime probe"),
                layout: &probe_layout,
                entries: &[
                    buf(0, &r.reservoirs[parity]),
                    buf(1, &r.reservoirs[parity ^ 1]),
                    buf(2, &r.temporal),
                ],
            });
            Some(RestirGroup {
                key: BindKey {
                    generation,
                    depth: view.clone(),
                    normal: view.clone(),
                    motion: view.clone(),
                    scene_depth: view.clone(),
                    ddgi_uniform: params.clone(),
                    ddgi_data: r.denoise_history.clone(),
                    materials: r.denoise_history.clone(),
                    hit_records: r.denoise_history.clone(),
                    hit_indices: r.denoise_history.clone(),
                    hit_vertices: r.denoise_history.clone(),
                    scene_epoch: 0,
                },
                phase2: group.clone(),
                group,
            })
        });
        assert!(r.groups.iter().all(Option::is_some));
        assert!(!RestirGiGpu::ensure_resources(
            &d,
            (4, 4),
            Extras::default(),
            &mut resources,
            &mut generation,
            &layout,
            &params
        ));
        assert!(
            resources
                .as_ref()
                .expect("buffer audit")
                .groups
                .iter()
                .all(Option::is_some)
        );
        assert_eq!(generation, 1);
        assert!(RestirGiGpu::ensure_resources(
            &d,
            (8, 4),
            Extras::default(),
            &mut resources,
            &mut generation,
            &layout,
            &params
        ));
        let r = resources.as_ref().expect("buffer audit");
        assert_eq!(generation, 2);
        assert!(r.groups.iter().all(Option::is_none));
        assert!(r.reservoirs.iter().all(|b| !old_pair.contains(b)));
        assert_ne!(r.temporal, old_temporal);
        assert_ne!(r.denoise_group, old_denoise);
        assert_eq!(r.temporal.size(), 8 * 4 * RESERVOIR_BYTES);
    }

    /// ADR-10164: the per-size rows equal the device wrapper's own buffer counters, on a
    /// device without ray queries too (the fixed two buffers need the ray-query pipelines and
    /// are checked by `restir_gi_buffer_report_matches_allocations`).
    #[test]
    fn per_size_allocations_match_the_device_counters() {
        let device = crate::test_device();
        let d = device.tracked();
        let layout = denoise_layout(&d);
        let params = d.create_buffer(&wgpu::BufferDescriptor {
            label: Some("GI memory test parameters"),
            size: 256,
            usage: wgpu::BufferUsages::UNIFORM,
            mapped_at_creation: false,
        });
        for (size, short_history, cell_side) in [
            ((1, 1), false, 0),
            ((7, 5), false, 0),
            ((64, 48), false, 0),
            ((64, 48), true, 0),
            ((1, 1), false, 5),
            ((64, 48), false, 5),
            ((64, 48), true, 5),
        ] {
            let extras = Extras {
                short_history,
                cell_side,
            };
            let before = crate::frame_stats::counters();
            let resources = RestirGiGpu::build_resources(&d, size, extras, &layout, &params);
            let created = crate::frame_stats::counters().since(before);
            let mut rows = Vec::new();
            resources.allocations(&mut rows);
            assert_eq!(rows.len() as u64, created.buffers, "{size:?}: {rows:?}");
            assert_eq!(
                rows.iter().map(|r| r.bytes).sum::<u64>(),
                created.buffer_bytes,
                "{size:?}: {rows:?}"
            );
            assert!(
                rows.iter()
                    .all(|r| r.per_size && r.kind == RestirGiAllocationKind::Buffer)
            );
            assert_eq!(created.textures, 0);
            // The switch adds the cells, the parameter block and three counters, nothing else.
            let confident = rows.iter().any(|r| r.label == L_CELLS);
            assert_eq!(confident, cell_side > 0);
            assert_eq!(
                rows.len(),
                6 + usize::from(short_history) + 2 * usize::from(confident)
            );
            let stats = rows
                .iter()
                .find(|r| r.label == L_STATS)
                .map(|r| r.bytes)
                .expect("the counters");
            assert_eq!(
                stats,
                if confident {
                    CONFIDENT_STATS_BYTES
                } else {
                    STATS_BYTES
                }
            );
        }
    }

    #[test]
    fn shader_parses_and_validates_with_ray_query_capability() {
        let module = naga::front::wgsl::parse_str(SOURCE)
            .map_err(|e| e.emit_to_string(SOURCE))
            .expect("restir_gi.wgsl parses");
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::RAY_QUERY | naga::valid::Capabilities::SHADER_FLOAT16,
        )
        .validate(&module)
        .expect("restir_gi.wgsl validates without vertex_return");
        for entry in [
            "gi_initial_temporal",
            "gi_spatial",
            "gi_resolve",
            "reproject",
            "antilag",
            "temporal",
            "variance",
            "atrous",
            "store_history",
            "gi_composite",
            "gi_retrace",
            "confidence_init",
            "confidence_filter",
        ] {
            assert!(module.entry_points.iter().any(|e| e.name == entry), "{entry}");
        }
    }

    #[test]
    fn parameter_layouts_match_wgsl() {
        assert_eq!(size_of::<ParamsGpu>(), 160);
        assert_eq!(size_of::<DenoiseParamsGpu>(), 112);
        assert_eq!(size_of::<ConfidenceParamsGpu>(), 48);
        assert_eq!(RESERVOIR_BYTES, 60);
        assert_eq!(DENOISE_HISTORY_BYTES, 24);
        assert_eq!(RestirGiGpu::bytes_at(64, 48), 64 * 48 * 204);
    }

    /// ADR-10164: per-pixel live storage must fit within ADR-10164's <= 240 B/px total
    /// target (<= 212 B/px in `RestirGiGpu` plus 28 B/px in `DepthGBuffer`, under 845 MiB at
    /// 2560x1440), verified both by `RestirGiGpu::bytes_at` and by live `TrackedDevice` buffer
    /// allocations across build, steady reuse, and resize.
    #[test]
    fn kib_render_gi_memory_restir_gi_per_pixel_cap_and_resize() {
        const GBUFFER_BYTES_PER_PX: u64 = 28;
        const ADR10164_MAX_TOTAL_BYTES_PER_PX: u64 = 240;
        const MAX_SAMPLER_BYTES_PER_PX: u64 = ADR10164_MAX_TOTAL_BYTES_PER_PX - GBUFFER_BYTES_PER_PX;

        for (w, h) in [(1920u32, 1080u32), (2560, 1440), (3840, 2160)] {
            let pixels = u64::from(w) * u64::from(h);
            let sampler_bytes = RestirGiGpu::bytes_at(w, h);
            let total_bytes = sampler_bytes + pixels * GBUFFER_BYTES_PER_PX;
            assert!(
                total_bytes <= pixels * ADR10164_MAX_TOTAL_BYTES_PER_PX,
                "{w}x{h}: ReSTIR GI allocates {} B/px ({:.1} MiB total), exceeding ADR-10164's {ADR10164_MAX_TOTAL_BYTES_PER_PX} B/px cap",
                total_bytes / pixels,
                total_bytes as f64 / (1024.0 * 1024.0),
            );
        }
        let mib_1440p = (RestirGiGpu::bytes_at(2560, 1440) + 2560 * 1440 * GBUFFER_BYTES_PER_PX) as f64
            / (1024.0 * 1024.0);
        assert!(
            mib_1440p < 845.0,
            "2560x1440 total {mib_1440p:.1} MiB must stay under ADR-10164's 845 MiB target"
        );

        let device = crate::test_device();
        let d = device.tracked();
        let layout = denoise_layout(&d);
        let params = d.create_buffer(&wgpu::BufferDescriptor {
            label: Some("kib restir gi cap params"),
            size: 256,
            usage: wgpu::BufferUsages::UNIFORM,
            mapped_at_creation: false,
        });
        let mut resources = None;
        let mut generation = 0;

        let before = crate::frame_stats::counters();
        assert!(RestirGiGpu::ensure_resources(
            &d,
            (64, 48),
            Extras::default(),
            &mut resources,
            &mut generation,
            &layout,
            &params
        ));
        let created = crate::frame_stats::counters().since(before);
        let pixels = 64u64 * 48;
        let mut rows = Vec::new();
        resources.as_ref().expect("resources").allocations(&mut rows);
        let reported: u64 = rows.iter().map(|r| r.bytes).sum();
        assert_eq!(reported, created.buffer_bytes);
        assert!(
            created.buffer_bytes <= pixels * MAX_SAMPLER_BYTES_PER_PX + 2 * STATS_BYTES,
            "live GPU allocations {} B ({:.1} B/px) exceed cap {} B/px",
            created.buffer_bytes,
            created.buffer_bytes as f64 / pixels as f64,
            MAX_SAMPLER_BYTES_PER_PX
        );

        // Steady size allocates nothing; resize drops old per-size buffers and stays under cap.
        let steady_before = crate::frame_stats::counters();
        assert!(!RestirGiGpu::ensure_resources(
            &d,
            (64, 48),
            Extras::default(),
            &mut resources,
            &mut generation,
            &layout,
            &params
        ));
        assert_eq!(crate::frame_stats::counters().since(steady_before).buffers, 0);

        let resize_before = crate::frame_stats::counters();
        assert!(RestirGiGpu::ensure_resources(
            &d,
            (96, 64),
            Extras::default(),
            &mut resources,
            &mut generation,
            &layout,
            &params
        ));
        let resized = crate::frame_stats::counters().since(resize_before);
        assert!(
            resized.buffer_bytes <= 96 * 64 * MAX_SAMPLER_BYTES_PER_PX + 2 * STATS_BYTES,
            "resized GPU allocations {} B exceed cap",
            resized.buffer_bytes
        );
    }
}
