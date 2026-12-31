// SPDX-License-Identifier: MPL-2.0
//! Ray-traced reflections, part 1: the traced pass (ADR-10115, `book/agents/rt-reflections.md`).
//!
//! Off by default. While [`FrameRenderer::set_rt_reflections`] has it on, a main-view frame on a
//! device with hardware ray queries traces one mirror ray per output texel (half resolution by
//! default) from every surface whose perceptual roughness is below the cutoff, against the shared
//! top-level acceleration structure the sun trace and ReSTIR GI build
//! (`sun_trace::SunTraceState::restir_scene`). A hit is shaded with the hit draw's base colour and
//! emissive under the sun (with a shadow ray) and the ambient term; a miss takes the flat sky of
//! the ambient term. The reflection texture is then blended over the lit HDR image before the
//! screen-space passes read it.
//!
//! The frame graph holds the optional `rt_reflections` node only while the switch is on
//! (ADR-4905): with it off the frame records nothing, creates nothing and its graph is the graph
//! of the frame before this module existed. Without ray queries the node is held but inactive and
//! the report says `rt_unsupported`.

use crate::parallel_finish::pass_cuts::SegmentedEncoder as _;

use regia_core::glam::{Mat4, Vec3};

use super::{Draw, FrameRenderer, FrameScene, MaterialEntry};
use crate::hwrt::sun_trace::{RAY_OFFSET_M, RAY_OFFSET_PER_M, sun_ray_length};
use crate::{RenderDevice, RenderError, TrackedDevice};

/// WGSL of the trace and its composite (`shaders/rt_hit_attributes.wgsl` +
/// `shaders/rt_reflections_ray_query.wgsl`, `enable wgpu_ray_query`).
pub const RT_REFLECTIONS_WGSL: &str = concat!(
    "enable wgpu_ray_query;\n",
    include_str!("../../shaders/rt_hit_attributes.wgsl"),
    "\n",
    include_str!("../../shaders/rt_reflections_ray_query.wgsl"),
);

/// Format of the reflection texture and of the composited HDR image.
pub const RT_REFLECTIONS_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;

/// The default roughness cutoff: surfaces at this perceptual roughness or rougher are not traced.
pub const RT_REFLECTIONS_DEFAULT_CUTOFF: f32 = 0.4;

/// Compute workgroup edge of both entry points.
const GROUP: u32 = 8;

/// The switch and its knobs ([`FrameRenderer::set_rt_reflections`], `render.set_rt_reflections`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RtReflectionsSettings {
    /// Trace reflections (off by default).
    pub on: bool,
    /// Perceptual roughness at or above which a surface is not traced, in (0, 1]
    /// ([`RT_REFLECTIONS_DEFAULT_CUTOFF`]).
    pub roughness_cutoff: f32,
    /// One ray per 2x2 pixels (the default) instead of one per pixel.
    pub half_res: bool,
    /// Denoise the trace before the composite (on by default, ADR-10185): temporal accumulation
    /// with disocclusion rejection, a roughness-aware variance-guided a-trous filter and a joint
    /// bilateral upsample. Off composites the raw trace, as part 1 did.
    pub denoise: bool,
}

impl Default for RtReflectionsSettings {
    fn default() -> Self {
        Self {
            on: false,
            roughness_cutoff: RT_REFLECTIONS_DEFAULT_CUTOFF,
            half_res: true,
            denoise: true,
        }
    }
}

impl RtReflectionsSettings {
    /// Checks the knobs.
    ///
    /// # Errors
    /// [`RtReflectionsError::InvalidCutoff`] when the cutoff is not a finite value in (0, 1].
    pub fn validate(&self) -> Result<(), RtReflectionsError> {
        let c = self.roughness_cutoff;
        if !c.is_finite() || c <= 0.0 || c > 1.0 {
            return Err(RtReflectionsError::InvalidCutoff(c));
        }
        Ok(())
    }

    /// The reflection texture's size for a `width` x `height` frame.
    #[must_use]
    pub fn output_size(&self, width: u32, height: u32) -> (u32, u32) {
        if self.half_res {
            (width.div_ceil(2).max(1), height.div_ceil(2).max(1))
        } else {
            (width.max(1), height.max(1))
        }
    }
}

/// Why [`FrameRenderer::set_rt_reflections`] refused settings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RtReflectionsError {
    /// The roughness cutoff is not a finite value in (0, 1].
    InvalidCutoff(f32),
}

impl RtReflectionsError {
    /// The agent-protocol error code: `rt_invalid_cutoff`.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidCutoff(_) => "rt_invalid_cutoff",
        }
    }
}

impl std::fmt::Display for RtReflectionsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidCutoff(c) => write!(f, "roughness_cutoff {c} must be a finite value in (0, 1]"),
        }
    }
}

impl std::error::Error for RtReflectionsError {}

/// Why the last main-view frame traced no reflections ([`RtReflectionsReport::reason`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtReflectionsReason {
    /// The switch is off.
    Off,
    /// The device has no hardware ray queries (`EXPERIMENTAL_RAY_QUERY`).
    Unsupported,
    /// The frame has no linear HDR image (no post stack and no temporal upscaling).
    NeedsLinearHdr,
    /// The frame has no single-sample depth prepass (MSAA, or the prepass is off).
    NeedsSingleSampleDepth,
    /// The HDR image is not `Rgba16Float`.
    HdrFormat,
    /// The view is held (static-screen reuse or a frozen temporal resolve): nothing new to trace.
    HeldFrame,
    /// The traced scene was refused or holds nothing.
    NoTlas,
    /// A GPU resource could not be made (see [`RtReflectionsReport::last_error`]).
    Failed,
}

impl RtReflectionsReason {
    /// Lowercase protocol code (`rt_off`, `rt_unsupported`, ...).
    #[must_use]
    pub fn code(self) -> &'static str {
        match self {
            Self::Off => "rt_off",
            Self::Unsupported => "rt_unsupported",
            Self::NeedsLinearHdr => "rt_needs_linear_hdr",
            Self::NeedsSingleSampleDepth => "rt_needs_single_sample_depth",
            Self::HdrFormat => "rt_hdr_format",
            Self::HeldFrame => "rt_held_frame",
            Self::NoTlas => "rt_no_tlas",
            Self::Failed => "rt_failed",
        }
    }

    /// One line for people.
    #[must_use]
    pub fn message(self) -> &'static str {
        match self {
            Self::Off => "ray-traced reflections are off",
            Self::Unsupported => "the device has no hardware ray queries; nothing is dispatched",
            Self::NeedsLinearHdr => "the frame has no linear HDR image (enable the post stack or TAA)",
            Self::NeedsSingleSampleDepth => "the frame needs a single-sample depth prepass",
            Self::HdrFormat => "the frame's HDR image is not Rgba16Float",
            Self::HeldFrame => "the view is held; the last composite is reused",
            Self::NoTlas => "the traced scene was refused or is empty",
            Self::Failed => "a GPU resource could not be made",
        }
    }
}

/// What the renderer did about ray-traced reflections ([`FrameRenderer::rt_reflections_report`],
/// `render.get_rt_reflections`).
#[derive(Debug, Clone, PartialEq)]
pub struct RtReflectionsReport {
    /// The settings in use.
    pub settings: RtReflectionsSettings,
    /// The last main-view frame traced and composited reflections.
    pub active: bool,
    /// Why it did not, when it did not.
    pub reason: Option<RtReflectionsReason>,
    /// Trace dispatches recorded so far (every frame that traced).
    pub dispatches: u64,
    /// Composite dispatches recorded so far.
    pub composites: u64,
    /// The reflection texture's size at the last trace.
    pub size: (u32, u32),
    /// Textures, buffers and pipelines made so far (they are kept between frames).
    pub resource_builds: u64,
    /// The last error, if a resource could not be made.
    pub last_error: Option<String>,
    /// Denoise dispatches recorded so far (temporal, a-trous and upsample passes; ADR-10185).
    pub denoise_dispatches: u64,
    /// Frames the denoiser's history has run since it last started over (0 = no history: the
    /// first frame, a resize, a settings change or the denoiser off).
    pub history_frames: u64,
}

impl Default for RtReflectionsReport {
    fn default() -> Self {
        Self {
            settings: RtReflectionsSettings::default(),
            active: false,
            reason: Some(RtReflectionsReason::Off),
            dispatches: 0,
            composites: 0,
            size: (0, 0),
            resource_builds: 0,
            last_error: None,
            denoise_dispatches: 0,
            history_frames: 0,
        }
    }
}

/// Which of the pass's images [`FrameRenderer::read_rt_reflections_stage`] reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtReflectionsStage {
    /// The raw trace: premultiplied radiance, weight in alpha (what [`FrameRenderer::read_rt_reflections`] reads).
    Trace,
    /// The denoised result at the trace's resolution (after the temporal and a-trous passes),
    /// premultiplied like the trace.
    Denoised,
    /// The denoiser's history record: r = eye distance (m, 0 where nothing was traced), g and b =
    /// the first two luminance moments, a = history length in frames (1 = this frame alone).
    History,
}

/// The reflection texture read back ([`FrameRenderer::read_rt_reflections`]).
#[derive(Debug, Clone, PartialEq)]
pub struct RtReflectionsImage {
    /// Width in texels.
    pub width: u32,
    /// Height in texels.
    pub height: u32,
    /// Row-major, top row first: reflected radiance times the HDR pre-exposure, premultiplied by
    /// the texel's weight (alpha; 0 where nothing was traced).
    pub texels: Vec<[f32; 4]>,
}

impl RtReflectionsImage {
    /// The texel at (`x`, `y`), `None` outside the image.
    #[must_use]
    pub fn texel(&self, x: u32, y: u32) -> Option<[f32; 4]> {
        if x >= self.width || y >= self.height {
            return None;
        }
        self.texels.get((y * self.width + x) as usize).copied()
    }
}

/// The uniform block of `rt_reflections_ray_query.wgsl` (`RtParams`).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
struct RtReflectionsUniform {
    world_from_clip: [[f32; 4]; 4],
    eye: [f32; 4],
    to_sun: [f32; 4],
    sun_color: [f32; 4],
    tune: [f32; 4],
    size: [u32; 4],
    counts: [u32; 4],
    ambient_tint: [f32; 4],
}

/// The denoiser's uniform block (`DenoiseParams` in `rt_reflections_ray_query.wgsl`).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
struct DenoiseUniform {
    world_from_clip: [[f32; 4]; 4],
    prev_clip_from_world: [[f32; 4]; 4],
    eye: [f32; 4],
    prev_eye: [f32; 4],
    tune: [f32; 4],
    size: [u32; 4],
    step: [u32; 4],
}

/// The a-trous filter's steps (output texels), one iteration each (ADR-10185).
const ATROUS_STEPS: [u32; 3] = [1, 2, 4];

/// Relative eye-distance mismatch above which a history tap is a disocclusion.
const HISTORY_DEPTH_TOLERANCE: f32 = 0.03;

/// Standard deviations of the current neighborhood the history is clamped to.
const HISTORY_CLAMP_SIGMAS: f32 = 2.0;

/// The camera the denoiser's history was made with.
#[derive(Clone, Copy, Debug, PartialEq)]
struct HistoryCamera {
    clip_from_world: Mat4,
    eye: Vec3,
    pre_exposure: f32,
}

/// The denoiser's textures, all at the trace's resolution.
struct DenoiseTargets {
    size: (u32, u32),
    /// Ping-pong history: premultiplied radiance and weight.
    history_color: [Target; 2],
    /// Ping-pong history record (`Rgba32Float`): eye distance, two luminance moments, history length.
    history_meta: [Target; 2],
    /// Normal (xyz) and perceptual roughness (w) of each traced texel.
    guide: Target,
    /// The a-trous ping-pong images; `color[0]` holds the result.
    color: [Target; 2],
    /// Their luminance variance (`R32Float`).
    variance: [Target; 2],
}

impl DenoiseTargets {
    fn new(d: &TrackedDevice, size: (u32, u32)) -> Self {
        let none = wgpu::TextureUsages::empty();
        let rgba = |label| Target::new(d, size, label, none);
        let var = |label| Target::with_format(d, size, label, none, wgpu::TextureFormat::R32Float);
        Self {
            size,
            history_color: [rgba("rt reflections history 0"), rgba("rt reflections history 1")],
            history_meta: [
                Target::with_format(
                    d,
                    size,
                    "rt reflections history record 0",
                    none,
                    wgpu::TextureFormat::Rgba32Float,
                ),
                Target::with_format(
                    d,
                    size,
                    "rt reflections history record 1",
                    none,
                    wgpu::TextureFormat::Rgba32Float,
                ),
            ],
            guide: rgba("rt reflections guide"),
            color: [rgba("rt reflections filter 0"), rgba("rt reflections filter 1")],
            variance: [var("rt reflections variance 0"), var("rt reflections variance 1")],
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
struct HitMaterialGpu {
    base_color: [f32; 4],
    emissive: [f32; 4],
}

impl Default for HitMaterialGpu {
    fn default() -> Self {
        Self {
            base_color: [0.8, 0.8, 0.8, 1.0],
            emissive: [0.0; 4],
        }
    }
}

/// The shader-contract rows of the pass's uniform and storage structs (ADR-3002): the ratchet
/// checks each against its struct in `rt_reflections_ray_query.wgsl` (ADR-10233).
pub(crate) fn contract_rows() -> Vec<crate::ContractRow> {
    const FILE: &str = "rt_reflections_ray_query.wgsl";
    vec![
        crate::contract_row!(
            FILE,
            "RtParams",
            RtReflectionsUniform {
                world_from_clip,
                eye,
                to_sun,
                sun_color,
                tune,
                size,
                counts,
                ambient_tint
            }
        ),
        crate::contract_row!(
            FILE,
            "DenoiseParams",
            DenoiseUniform {
                world_from_clip,
                prev_clip_from_world,
                eye,
                prev_eye,
                tune,
                size,
                step
            }
        ),
        crate::contract_row!(FILE, "HitMaterial", HitMaterialGpu { base_color, emissive }),
    ]
}

/// A storage texture with its storage and sampled views.
struct Target {
    texture: wgpu::Texture,
    storage: wgpu::TextureView,
    sampled: wgpu::TextureView,
    size: (u32, u32),
    format: wgpu::TextureFormat,
}

impl Target {
    fn new(d: &TrackedDevice, size: (u32, u32), label: &'static str, extra: wgpu::TextureUsages) -> Self {
        Self::with_format(d, size, label, extra, RT_REFLECTIONS_FORMAT)
    }

    fn with_format(
        d: &TrackedDevice,
        size: (u32, u32),
        label: &'static str,
        extra: wgpu::TextureUsages,
        format: wgpu::TextureFormat,
    ) -> Self {
        let texture = d.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d {
                width: size.0,
                height: size.1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::STORAGE_BINDING
                | wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_SRC
                | extra,
            view_formats: &[],
        });
        let view = |usage: wgpu::TextureUsages| {
            texture.create_view(&wgpu::TextureViewDescriptor {
                label: Some(label),
                usage: Some(usage),
                ..Default::default()
            })
        };
        let storage = view(wgpu::TextureUsages::STORAGE_BINDING);
        // Every usage the texture has: the passes after the composite sample, copy and draw into
        // the composited image through this view.
        let sampled = texture.create_view(&wgpu::TextureViewDescriptor {
            label: Some(label),
            ..Default::default()
        });
        Self {
            texture,
            storage,
            sampled,
            size,
            format,
        }
    }
}

struct Pipelines {
    trace_layout: wgpu::BindGroupLayout,
    trace: wgpu::ComputePipeline,
    composite_layout: wgpu::BindGroupLayout,
    composite: wgpu::ComputePipeline,
    temporal_layout: wgpu::BindGroupLayout,
    temporal: wgpu::ComputePipeline,
    atrous_layout: wgpu::BindGroupLayout,
    atrous: wgpu::ComputePipeline,
    upsample_layout: wgpu::BindGroupLayout,
    upsample: wgpu::ComputePipeline,
    shader_epoch: u64,
}

/// What one frame's trace reads ([`FrameRenderer::record_rt_reflections`]).
pub(super) struct RtReflectionsInputs<'a> {
    pub(super) scene: &'a FrameScene<'a>,
    pub(super) view_pass: bool,
    pub(super) linear_hdr: bool,
    pub(super) samples: u32,
    pub(super) color_format: wgpu::TextureFormat,
    pub(super) held: bool,
    pub(super) hdr_view: Option<&'a wgpu::TextureView>,
    pub(super) depth_view: &'a wgpu::TextureView,
    pub(super) size: (u32, u32),
    pub(super) view_proj: Mat4,
    pub(super) viewport: [f32; 4],
    pub(super) pre_exposure: f32,
    pub(super) draws: &'a [Draw],
}

/// Renderer-owned state: empty until the switch is on and a frame traces.
#[derive(Default)]
pub(super) struct RtReflectionsState {
    settings: RtReflectionsSettings,
    report: RtReflectionsReport,
    pipelines: Option<Pipelines>,
    params: Option<wgpu::Buffer>,
    param_bytes: Vec<u8>,
    sampler: Option<wgpu::Sampler>,
    reflection: Option<Target>,
    composited: Option<Target>,
    material_records: Vec<HitMaterialGpu>,
    material_previous: Vec<u8>,
    material_buffer: Option<wgpu::Buffer>,
    material_capacity: usize,
    /// The denoiser's textures (made on the first denoised frame).
    denoise: Option<DenoiseTargets>,
    /// One uniform buffer per a-trous step (the temporal and upsample passes read the first),
    /// with the bytes last written to it.
    denoise_params: Vec<(wgpu::Buffer, Vec<u8>)>,
    /// Which history slot holds the last frame's result.
    history_ix: usize,
    /// The camera of the last frame's history (`None`: start over).
    history: Option<HistoryCamera>,
    /// Advances every traced frame: the stochastic directions' seed.
    frame_seed: u32,
    /// The profile's request the renderer last applied (ADR-10233,
    /// [`FrameRenderer::sync_profile_rt_reflections`]); starts at `false`, the off default.
    pub(super) profile_request: bool,
}

/// Why a frame with the switch on traces nothing, before the scene is looked at; `None` when it
/// may trace. Pure, so every rule has a unit test.
pub(super) fn frame_skip(
    ray_query: bool,
    linear_hdr: bool,
    single_sample_depth: bool,
    color_format: wgpu::TextureFormat,
    held: bool,
) -> Option<RtReflectionsReason> {
    if !ray_query {
        Some(RtReflectionsReason::Unsupported)
    } else if !linear_hdr {
        Some(RtReflectionsReason::NeedsLinearHdr)
    } else if !single_sample_depth {
        Some(RtReflectionsReason::NeedsSingleSampleDepth)
    } else if color_format != RT_REFLECTIONS_FORMAT {
        Some(RtReflectionsReason::HdrFormat)
    } else if held {
        Some(RtReflectionsReason::HeldFrame)
    } else {
        None
    }
}

fn entry(binding: u32, ty: wgpu::BindingType) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty,
        count: None,
    }
}

fn uniform_entry() -> wgpu::BindGroupLayoutEntry {
    uniform_at(0)
}

fn uniform_at(binding: u32) -> wgpu::BindGroupLayoutEntry {
    entry(
        binding,
        wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: None,
        },
    )
}

fn color_entry() -> wgpu::BindGroupLayoutEntry {
    entry(
        2,
        wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: false },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
    )
}

fn storage_out(binding: u32) -> wgpu::BindGroupLayoutEntry {
    storage_out_as(binding, RT_REFLECTIONS_FORMAT)
}

fn storage_out_as(binding: u32, format: wgpu::TextureFormat) -> wgpu::BindGroupLayoutEntry {
    entry(
        binding,
        wgpu::BindingType::StorageTexture {
            access: wgpu::StorageTextureAccess::WriteOnly,
            format,
            view_dimension: wgpu::TextureViewDimension::D2,
        },
    )
}

/// An unfilterable float texture binding (read with `textureLoad`).
fn texture_in(binding: u32) -> wgpu::BindGroupLayoutEntry {
    entry(
        binding,
        wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: false },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
    )
}

impl Pipelines {
    fn new(d: &TrackedDevice) -> Self {
        let _span = tracing::info_span!("rt_reflections_pipelines").entered();
        let trace_layout = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("rt reflections trace"),
            entries: &[
                uniform_entry(),
                entry(
                    1,
                    wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Depth,
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                ),
                color_entry(),
                entry(
                    3,
                    wgpu::BindingType::AccelerationStructure { vertex_return: false },
                ),
                entry(
                    4,
                    wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: true },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                ),
                storage_out(5),
                entry(
                    25,
                    wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: true },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                ),
                entry(
                    26,
                    wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: true },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                ),
                entry(
                    27,
                    wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: true },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                ),
            ],
        });
        let composite_layout = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("rt reflections composite"),
            entries: &[
                uniform_entry(),
                color_entry(),
                entry(
                    6,
                    wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                ),
                entry(7, wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering)),
                storage_out(8),
            ],
        });
        let depth_in = |binding| {
            entry(
                binding,
                wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Depth,
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
            )
        };
        let r32 = wgpu::TextureFormat::R32Float;
        let rgba32 = wgpu::TextureFormat::Rgba32Float;
        let temporal_layout = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("rt reflections temporal"),
            entries: &[
                uniform_at(10),
                depth_in(11),
                texture_in(12),
                texture_in(13),
                texture_in(14),
                texture_in(15),
                storage_out(16),
                storage_out_as(17, rgba32),
                storage_out(18),
                storage_out_as(19, r32),
            ],
        });
        let atrous_layout = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("rt reflections a-trous"),
            entries: &[
                uniform_at(10),
                texture_in(20),
                texture_in(21),
                texture_in(22),
                texture_in(23),
                storage_out(16),
                storage_out_as(19, r32),
            ],
        });
        let upsample_layout = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("rt reflections upsample"),
            entries: &[
                uniform_at(10),
                depth_in(11),
                texture_in(12),
                texture_in(20),
                texture_in(22),
                texture_in(23),
                storage_out(24),
            ],
        });
        let module = d.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("rt reflections"),
            source: wgpu::ShaderSource::Wgsl(RT_REFLECTIONS_WGSL.into()),
        });
        let pipeline = |layout: &wgpu::BindGroupLayout, entry_point: &'static str| {
            let pipeline_layout = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some(entry_point),
                bind_group_layouts: &[Some(layout)],
                immediate_size: 0,
            });
            d.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(entry_point),
                layout: Some(&pipeline_layout),
                module: &module,
                entry_point: Some(entry_point),
                compilation_options: Default::default(),
                cache: crate::pipeline_cache::cache_for(d).as_deref(),
            })
        };
        let trace = pipeline(&trace_layout, "trace_reflections");
        let composite = pipeline(&composite_layout, "composite_reflections");
        let temporal = pipeline(&temporal_layout, "temporal_reflections");
        let atrous = pipeline(&atrous_layout, "atrous_reflections");
        let upsample = pipeline(&upsample_layout, "upsample_composite");
        Self {
            trace_layout,
            trace,
            composite_layout,
            composite,
            temporal_layout,
            temporal,
            atrous_layout,
            atrous,
            upsample_layout,
            upsample,
            shader_epoch: crate::shader_reload::shader_epoch(),
        }
    }
}

impl RtReflectionsState {
    pub(super) fn settings(&self) -> RtReflectionsSettings {
        self.settings
    }

    /// Whether the frame should build the shared traced scene for this pass (the switch is on and
    /// the device can trace).
    pub(super) fn wants_tlas(&self, features: wgpu::Features) -> bool {
        self.settings.on && features.contains(wgpu::Features::EXPERIMENTAL_RAY_QUERY)
    }

    fn set_settings(&mut self, settings: RtReflectionsSettings) -> Result<(), RtReflectionsError> {
        settings.validate()?;
        if !settings.on {
            // Off releases everything: an off renderer holds nothing for this pass.
            *self = Self {
                report: RtReflectionsReport {
                    dispatches: self.report.dispatches,
                    composites: self.report.composites,
                    resource_builds: self.report.resource_builds,
                    denoise_dispatches: self.report.denoise_dispatches,
                    ..RtReflectionsReport::default()
                },
                profile_request: self.profile_request,
                ..Self::default()
            };
        }
        if settings != self.settings {
            // New knobs (cutoff, resolution, denoiser) make the history another signal.
            self.history = None;
            self.report.history_frames = 0;
        }
        self.settings = settings;
        self.report.settings = settings;
        if settings.on && self.report.reason == Some(RtReflectionsReason::Off) {
            self.report.reason = None;
        }
        Ok(())
    }

    fn skip(&mut self, reason: RtReflectionsReason) {
        self.report.active = false;
        self.report.reason = Some(reason);
    }

    fn upload_materials(
        &mut self,
        d: &TrackedDevice,
        belt: &mut crate::staging::StagingBelt,
        encoder: &mut wgpu::CommandEncoder,
        draws: &[Draw],
        materials: &crate::key_hash::KeyMap<u64, MaterialEntry>,
    ) {
        // The same table ReSTIR GI builds: the instance custom data is the draw index + 1.
        self.material_records.clear();
        self.material_records.reserve(draws.len().max(1));
        for draw in draws {
            let params = materials.get(&draw.material).map(|entry| &entry.params);
            self.material_records
                .push(params.map_or_else(HitMaterialGpu::default, |p| HitMaterialGpu {
                    base_color: p.base_color,
                    emissive: p.emissive,
                }));
        }
        if self.material_records.is_empty() {
            self.material_records.push(HitMaterialGpu::default());
        }
        if self.material_capacity < self.material_records.len() {
            self.material_capacity = self.material_records.len().next_power_of_two();
            self.material_buffer = Some(d.create_buffer(&wgpu::BufferDescriptor {
                label: Some("rt reflections hit materials"),
                size: (self.material_capacity * size_of::<HitMaterialGpu>()) as u64,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }));
            self.material_previous.clear();
            self.report.resource_builds += 1;
        }
        if let Some(buffer) = self.material_buffer.as_ref() {
            belt.write_if_changed(
                d,
                encoder,
                buffer,
                bytemuck::cast_slice(&self.material_records),
                &mut self.material_previous,
            );
        }
    }

    /// Makes (or keeps) the pipelines, the parameter buffer, the sampler and the two targets.
    fn ensure_resources(&mut self, d: &TrackedDevice, full: (u32, u32), out: (u32, u32)) {
        let epoch = crate::shader_reload::shader_epoch();
        if self.pipelines.as_ref().is_none_or(|p| p.shader_epoch != epoch) {
            self.pipelines = Some(Pipelines::new(d));
            self.report.resource_builds += 1;
        }
        if self.params.is_none() {
            self.params = Some(d.create_buffer(&wgpu::BufferDescriptor {
                label: Some("rt reflections params"),
                size: size_of::<RtReflectionsUniform>() as u64,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }));
            self.param_bytes.clear();
            self.report.resource_builds += 1;
        }
        if self.sampler.is_none() {
            self.sampler = Some(d.create_sampler(&wgpu::SamplerDescriptor {
                label: Some("rt reflections"),
                mag_filter: wgpu::FilterMode::Linear,
                min_filter: wgpu::FilterMode::Linear,
                ..Default::default()
            }));
        }
        if self.reflection.as_ref().is_none_or(|t| t.size != out) {
            self.reflection = Some(Target::new(
                d,
                out,
                "rt reflections",
                wgpu::TextureUsages::empty(),
            ));
            self.report.resource_builds += 1;
        }
        if self.composited.as_ref().is_none_or(|t| t.size != full) {
            // The screen-space and outdoor passes after it read, copy and draw into this image.
            let extra = wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_DST;
            self.composited = Some(Target::new(d, full, "rt reflections composite", extra));
            self.report.resource_builds += 1;
        }
        if !self.settings.denoise {
            if self.denoise.take().is_some() {
                self.history = None;
            }
            return;
        }
        if self.denoise.as_ref().is_none_or(|t| t.size != out) {
            self.denoise = Some(DenoiseTargets::new(d, out));
            // A new size starts the history over.
            self.history = None;
            self.report.resource_builds += 1;
        }
        while self.denoise_params.len() < ATROUS_STEPS.len() {
            let buffer = d.create_buffer(&wgpu::BufferDescriptor {
                label: Some("rt reflections denoise params"),
                size: size_of::<DenoiseUniform>() as u64,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            self.denoise_params.push((buffer, Vec::new()));
            self.report.resource_builds += 1;
        }
    }

    /// Which slot the next frame's history is written to, and the history-camera uniform fields
    /// (`prev_clip_from_world`, `prev_eye`, the exposure ratio) for a frame with `camera`.
    fn history_inputs(&self, camera: &HistoryCamera) -> ([[f32; 4]; 4], [f32; 4], f32) {
        match self.history {
            Some(h) => (
                h.clip_from_world.to_cols_array_2d(),
                [h.eye.x, h.eye.y, h.eye.z, 1.0],
                if h.pre_exposure > 0.0 {
                    camera.pre_exposure / h.pre_exposure
                } else {
                    1.0
                },
            ),
            None => (Mat4::IDENTITY.to_cols_array_2d(), [0.0; 4], 1.0),
        }
    }
}

/// The frame's views the denoiser reads and writes.
struct DenoiseViews<'a> {
    depth: &'a wgpu::TextureView,
    hdr: &'a wgpu::TextureView,
    raw: &'a wgpu::TextureView,
    composited: &'a wgpu::TextureView,
    /// The history slot read (the other one is written).
    read_slot: usize,
    full: (u32, u32),
    out: (u32, u32),
}

fn uniform(binding: u32, buffer: &wgpu::Buffer) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: buffer.as_entire_binding(),
    }
}

fn bind(binding: u32, view: &wgpu::TextureView) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: wgpu::BindingResource::TextureView(view),
    }
}

/// Records the temporal pass, the a-trous iterations and the upsampling composite (ADR-10185).
fn record_denoise(
    d: &TrackedDevice,
    encoder: &mut wgpu::CommandEncoder,
    pipes: &Pipelines,
    t: &DenoiseTargets,
    params: &[(wgpu::Buffer, Vec<u8>)],
    views: &DenoiseViews<'_>,
) {
    let _span = tracing::info_span!("rt_reflections_denoise").entered();
    let (prev, cur) = (views.read_slot, views.read_slot ^ 1);
    let (full, out) = (views.full, views.out);
    let Some((first, _)) = params.first() else {
        return;
    };
    let run = |encoder: &mut wgpu::CommandEncoder,
               label: &'static str,
               pipeline: &wgpu::ComputePipeline,
               group: &wgpu::BindGroup,
               size: (u32, u32)| {
        let mut pass = encoder.segmented_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some(label),
            timestamp_writes: None,
        });
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, group, &[]);
        pass.dispatch_workgroups(size.0.div_ceil(GROUP), size.1.div_ceil(GROUP), 1);
    };
    let temporal = d.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("rt reflections temporal"),
        layout: &pipes.temporal_layout,
        entries: &[
            uniform(10, first),
            bind(11, views.depth),
            bind(12, views.hdr),
            bind(13, views.raw),
            bind(14, &t.history_color[prev].sampled),
            bind(15, &t.history_meta[prev].sampled),
            bind(16, &t.history_color[cur].storage),
            bind(17, &t.history_meta[cur].storage),
            bind(18, &t.guide.storage),
            bind(19, &t.variance[1].storage),
        ],
    });
    run(
        encoder,
        "rt reflections temporal",
        &pipes.temporal,
        &temporal,
        out,
    );
    // Iteration i reads (color, variance) and writes the other pair; the first reads the
    // temporal result, and the last (an odd count) lands in `color[0]`.
    for (i, (buffer, _)) in params.iter().enumerate() {
        let (src_color, src_var) = if i == 0 {
            (&t.history_color[cur], &t.variance[1])
        } else {
            (&t.color[(i + 1) % 2], &t.variance[(i + 1) % 2])
        };
        let dst = i % 2;
        let group = d.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("rt reflections a-trous"),
            layout: &pipes.atrous_layout,
            entries: &[
                uniform(10, buffer),
                bind(20, &src_color.sampled),
                bind(21, &src_var.sampled),
                bind(22, &t.guide.sampled),
                bind(23, &t.history_meta[cur].sampled),
                bind(16, &t.color[dst].storage),
                bind(19, &t.variance[dst].storage),
            ],
        });
        run(encoder, "rt reflections a-trous", &pipes.atrous, &group, out);
    }
    let upsample = d.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("rt reflections upsample"),
        layout: &pipes.upsample_layout,
        entries: &[
            uniform(10, first),
            bind(11, views.depth),
            bind(12, views.hdr),
            bind(20, &t.color[0].sampled),
            bind(22, &t.guide.sampled),
            bind(23, &t.history_meta[cur].sampled),
            bind(24, views.composited),
        ],
    });
    run(
        encoder,
        "rt reflections upsample",
        &pipes.upsample,
        &upsample,
        full,
    );
}

/// Bytes per texel of a read-back reflection texture format (`Rgba32Float` for `History`,
/// `Rgba16Float` for `Trace` and `Denoised`).
fn stage_texel_bytes(format: wgpu::TextureFormat) -> u32 {
    match format {
        wgpu::TextureFormat::Rgba32Float => 16,
        _ => 8,
    }
}

/// Decodes padded GPU readback rows of a reflection stage texture (`Rgba16Float` or
/// `Rgba32Float`) into `[f32; 4]` texels, top row first.
fn decode_stage_rows(
    mapped: &[u8],
    width: u32,
    height: u32,
    padded: u32,
    format: wgpu::TextureFormat,
) -> Vec<[f32; 4]> {
    let row = (width * stage_texel_bytes(format)) as usize;
    let mut texels = Vec::with_capacity((width * height) as usize);
    for y in 0..height as usize {
        let start = y * padded as usize;
        let slice = &mapped[start..start + row];
        if format == wgpu::TextureFormat::Rgba32Float {
            let (floats, _) = slice.as_chunks::<16>();
            for texel in floats {
                let channel = |i: usize| {
                    f32::from_le_bytes([texel[4 * i], texel[4 * i + 1], texel[4 * i + 2], texel[4 * i + 3]])
                };
                texels.push([channel(0), channel(1), channel(2), channel(3)]);
            }
        } else {
            let (halves, _) = slice.as_chunks::<8>();
            for texel in halves {
                let channel = |i: usize| {
                    super::readback::f16_to_f32(u16::from_le_bytes([texel[2 * i], texel[2 * i + 1]]))
                };
                texels.push([channel(0), channel(1), channel(2), channel(3)]);
            }
        }
    }
    texels
}

impl FrameRenderer {
    /// The ray-traced reflections' settings.
    #[must_use]
    pub fn rt_reflections(&self) -> RtReflectionsSettings {
        self.rt_reflections.settings()
    }

    /// Switches ray-traced reflections and sets their knobs (off by default, ADR-10115). On
    /// holds the frame graph's `rt_reflections` node; off drops it and releases every resource
    /// the pass made. A device without ray queries keeps the switch but traces nothing: the
    /// report says `rt_unsupported`.
    ///
    /// # Errors
    /// [`RtReflectionsError::InvalidCutoff`]; the old settings stay.
    pub fn set_rt_reflections(&mut self, settings: RtReflectionsSettings) -> Result<(), RtReflectionsError> {
        self.rt_reflections.set_settings(settings)?;
        let options = self.extension_passes.graph_options();
        if options.rt_reflections != settings.on {
            self.extension_passes
                .set_graph_options(super::frame_graph::FrameGraphOptions {
                    rt_reflections: settings.on,
                    ..options
                });
        }
        Ok(())
    }

    /// Applies the profile's ray-traced reflections request ([`crate::RenderProfile::rt_reflections`],
    /// ADR-10233) when it differs from the one last applied: a preset whose row turns the pass on,
    /// or a host's opt-in, switches it on with the current knobs, and a change back switches it off.
    /// An unchanged request leaves the settings alone, so [`Self::set_rt_reflections`] (and
    /// `render.set_rt_reflections`) keeps its choice until the profile changes again. The runtime
    /// calls this every frame; the first request it applies is a change from `false`. Returns
    /// whether the switch moved.
    pub fn sync_profile_rt_reflections(&mut self, requested: bool) -> bool {
        if requested == self.rt_reflections.profile_request {
            return false;
        }
        self.rt_reflections.profile_request = requested;
        let current = self.rt_reflections();
        if current.on == requested {
            return false;
        }
        // The knobs were validated when they were set; only the switch changes.
        let settings = RtReflectionsSettings {
            on: requested,
            ..current
        };
        if let Err(err) = self.set_rt_reflections(settings) {
            tracing::warn!(target: "regia_render", %err, "profile's ray-traced reflections request refused");
            return false;
        }
        true
    }

    /// The profile request [`Self::sync_profile_rt_reflections`] last applied (ADR-10233).
    #[must_use]
    pub fn rt_reflections_profile_request(&self) -> bool {
        self.rt_reflections.profile_request
    }

    /// What the last main-view frame did about ray-traced reflections.
    #[must_use]
    pub fn rt_reflections_report(&self) -> RtReflectionsReport {
        self.rt_reflections.report.clone()
    }

    /// Reads the last frame's reflection texture back (`None` before a traced frame). Blocks on
    /// the GPU: tests and tools only.
    ///
    /// # Errors
    /// The readback failed.
    pub fn read_rt_reflections(
        &self,
        device: &RenderDevice,
    ) -> Result<Option<RtReflectionsImage>, RenderError> {
        self.read_rt_reflections_stage(device, RtReflectionsStage::Trace)
    }

    /// Reads one of the last frame's images back (`None` before a traced frame, and for
    /// [`RtReflectionsStage::Denoised`] / [`RtReflectionsStage::History`] while the denoiser is
    /// off). Blocks on the GPU: tests and tools only.
    ///
    /// # Errors
    /// The readback failed.
    pub fn read_rt_reflections_stage(
        &self,
        device: &RenderDevice,
        stage: RtReflectionsStage,
    ) -> Result<Option<RtReflectionsImage>, RenderError> {
        let state = &self.rt_reflections;
        if state.report.dispatches == 0 {
            return Ok(None);
        }
        let target = match stage {
            RtReflectionsStage::Trace => state.reflection.as_ref(),
            RtReflectionsStage::Denoised => state.denoise.as_ref().map(|t| &t.color[0]),
            RtReflectionsStage::History => state.denoise.as_ref().map(|t| &t.history_meta[state.history_ix]),
        };
        let Some(target) = target else {
            return Ok(None);
        };
        if stage != RtReflectionsStage::Trace && state.history.is_none() {
            return Ok(None);
        }
        let (width, height) = target.size;
        let row = width * stage_texel_bytes(target.format);
        let padded = row.div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT) * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let buffer = device.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("rt reflections readback"),
            size: u64::from(padded) * u64::from(height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = device
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("rt reflections readback"),
            });
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &target.texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded),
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
        buffer.slice(..).map_async(wgpu::MapMode::Read, move |result| {
            let _ = tx.send(result);
        });
        device
            .tracked()
            .poll(wgpu::PollType::wait_indefinitely())
            .map_err(RenderError::Poll)?;
        rx.recv()
            .map_err(|_| RenderError::Readback("map callback dropped".into()))?
            .map_err(|e| RenderError::Readback(e.to_string()))?;
        let texels = {
            let mapped = buffer
                .slice(..)
                .get_mapped_range()
                .map_err(|e| RenderError::Readback(e.to_string()))?;
            decode_stage_rows(&mapped, width, height, padded, target.format)
        };
        buffer.unmap();
        Ok(Some(RtReflectionsImage {
            width,
            height,
            texels,
        }))
    }

    /// The `rt_reflections` node (a step of `render_into`, ADR-10115): traces and composites over
    /// `inputs.hdr_view` and returns the composited image the screen-space passes read instead, or
    /// `None` when the frame keeps its HDR image (switch off, unsupported, a held view, ...).
    pub(super) fn record_rt_reflections(
        &mut self,
        d: &TrackedDevice,
        q: &crate::device::TrackedQueue,
        encoder: &mut wgpu::CommandEncoder,
        inputs: &RtReflectionsInputs<'_>,
    ) -> Option<wgpu::TextureView> {
        // The traced sky is flat: the tint times the ambient color, without the sky gradient flag.
        let [tint_r, tint_g, tint_b, _] = self.flat_ambient_row();
        let state = &mut self.rt_reflections;
        if !state.settings.on {
            // Not held by the graph either: nothing to enter.
            return None;
        }
        let main_view = !inputs.view_pass;
        let skip = frame_skip(
            d.features().contains(wgpu::Features::EXPERIMENTAL_RAY_QUERY),
            inputs.linear_hdr && inputs.hdr_view.is_some(),
            inputs.samples == 1 && inputs.scene.depth_prepass,
            inputs.color_format,
            inputs.held,
        )
        // Probe captures and texture views keep their HDR image in this slice.
        .or(if main_view {
            None
        } else {
            Some(RtReflectionsReason::HeldFrame)
        });
        if let Some(reason) = skip {
            self.extension_passes
                .dispatch
                .enter(super::frame_graph::BuiltinNode::RtReflections, false);
            if main_view {
                self.rt_reflections.skip(reason);
            }
            return None;
        }
        let hdr_view = inputs.hdr_view?;
        let Some((tlas, hit_bindings, _epoch)) = self.sun_trace.restir_scene(
            d,
            q,
            encoder,
            &super::sun_trace::SunTraceInputs {
                scene: inputs.scene,
                variant: crate::hwrt::SunShadowVariant::RayQuery,
                depth_view: inputs.depth_view,
                size: inputs.size,
                view_proj: inputs.view_proj,
                viewport: inputs.viewport,
                meshes: &self.meshes,
                draws: inputs.draws,
            },
        ) else {
            self.extension_passes
                .dispatch
                .enter(super::frame_graph::BuiltinNode::RtReflections, false);
            self.rt_reflections.skip(RtReflectionsReason::NoTlas);
            return None;
        };
        if !self
            .extension_passes
            .dispatch
            .enter(super::frame_graph::BuiltinNode::RtReflections, true)
        {
            return None;
        }
        let _span = tracing::info_span!("rt_reflections").entered();
        let _crumb = crate::breadcrumbs::frame_pass("rt_reflections");
        let state = &mut self.rt_reflections;
        let full = (inputs.size.0.max(1), inputs.size.1.max(1));
        let out = state.settings.output_size(full.0, full.1);
        state.ensure_resources(d, full, out);
        state.upload_materials(d, &mut self.belt, encoder, inputs.draws, &self.materials);
        let (Some(pipes), Some(params), Some(sampler), Some(reflection), Some(composited), Some(materials)) = (
            state.pipelines.as_ref(),
            state.params.as_ref(),
            state.sampler.as_ref(),
            state.reflection.as_ref(),
            state.composited.as_ref(),
            state.material_buffer.as_ref(),
        ) else {
            state.report.last_error = Some("rt reflections resources were not made".into());
            state.skip(RtReflectionsReason::Failed);
            return None;
        };
        let scene = inputs.scene;
        let to_sun = -Vec3::from_array(scene.directional.direction).normalize_or_zero();
        let sun_lux = if to_sun == Vec3::ZERO {
            0.0
        } else {
            scene.directional.illuminance.max(0.0)
        };
        let uniform = RtReflectionsUniform {
            world_from_clip: inputs.view_proj.inverse().to_cols_array_2d(),
            eye: [scene.eye[0], scene.eye[1], scene.eye[2], inputs.pre_exposure],
            to_sun: [to_sun.x, to_sun.y, to_sun.z, sun_lux],
            sun_color: [
                scene.directional.color[0],
                scene.directional.color[1],
                scene.directional.color[2],
                scene.ambient_lux.max(0.0),
            ],
            tune: [
                state.settings.roughness_cutoff,
                RAY_OFFSET_M,
                RAY_OFFSET_PER_M,
                sun_ray_length(scene.far),
            ],
            size: [full.0, full.1, out.0, out.1],
            counts: [
                state.material_records.len() as u32,
                if state.settings.half_res { 2 } else { 1 },
                state.frame_seed,
                0,
            ],
            ambient_tint: [tint_r, tint_g, tint_b, 1.0],
        };
        state.frame_seed = state.frame_seed.wrapping_add(1);
        self.belt.write_if_changed(
            d,
            encoder,
            params,
            bytemuck::bytes_of(&uniform),
            &mut state.param_bytes,
        );
        let trace_bg = d.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("rt reflections trace"),
            layout: &pipes.trace_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: params.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(inputs.depth_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(hdr_view),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::AccelerationStructure(tlas),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: materials.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: wgpu::BindingResource::TextureView(&reflection.storage),
                },
                wgpu::BindGroupEntry {
                    binding: 25,
                    resource: hit_bindings.records.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 26,
                    resource: hit_bindings.indices.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 27,
                    resource: hit_bindings.vertices.as_entire_binding(),
                },
            ],
        });
        {
            let mut pass = encoder.segmented_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("rt reflections trace"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&pipes.trace);
            pass.set_bind_group(0, &trace_bg, &[]);
            pass.dispatch_workgroups(out.0.div_ceil(GROUP), out.1.div_ceil(GROUP), 1);
        }
        let denoised = if let Some(targets) = state.denoise.as_ref() {
            let camera = HistoryCamera {
                clip_from_world: inputs.view_proj,
                eye: Vec3::from_array(scene.eye),
                pre_exposure: inputs.pre_exposure,
            };
            let (prev_clip_from_world, prev_eye, ratio) = state.history_inputs(&camera);
            let stride = if state.settings.half_res { 2 } else { 1 };
            for (i, step) in ATROUS_STEPS.iter().enumerate() {
                let block = DenoiseUniform {
                    world_from_clip: uniform.world_from_clip,
                    prev_clip_from_world,
                    eye: [camera.eye.x, camera.eye.y, camera.eye.z, ratio],
                    prev_eye,
                    tune: [
                        state.settings.roughness_cutoff,
                        HISTORY_DEPTH_TOLERANCE,
                        HISTORY_CLAMP_SIGMAS,
                        0.0,
                    ],
                    size: [full.0, full.1, out.0, out.1],
                    step: [stride, *step, 0, 0],
                };
                if let Some((buffer, previous)) = state.denoise_params.get_mut(i) {
                    self.belt
                        .write_if_changed(d, encoder, buffer, bytemuck::bytes_of(&block), previous);
                }
            }
            let had_history = state.history.is_some();
            let prev = state.history_ix;
            let cur = prev ^ 1;
            record_denoise(
                d,
                encoder,
                pipes,
                targets,
                &state.denoise_params,
                &DenoiseViews {
                    depth: inputs.depth_view,
                    hdr: hdr_view,
                    raw: &reflection.sampled,
                    composited: &composited.storage,
                    read_slot: prev,
                    full,
                    out,
                },
            );
            state.history_ix = cur;
            state.history = Some(camera);
            state.report.history_frames = if had_history {
                state.report.history_frames + 1
            } else {
                0
            };
            state.report.denoise_dispatches += 2 + ATROUS_STEPS.len() as u64;
            true
        } else {
            false
        };
        if !denoised {
            let composite_bg = d.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("rt reflections composite"),
                layout: &pipes.composite_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: params.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::TextureView(hdr_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 6,
                        resource: wgpu::BindingResource::TextureView(&reflection.sampled),
                    },
                    wgpu::BindGroupEntry {
                        binding: 7,
                        resource: wgpu::BindingResource::Sampler(sampler),
                    },
                    wgpu::BindGroupEntry {
                        binding: 8,
                        resource: wgpu::BindingResource::TextureView(&composited.storage),
                    },
                ],
            });
            let mut pass = encoder.segmented_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("rt reflections composite"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&pipes.composite);
            pass.set_bind_group(0, &composite_bg, &[]);
            pass.dispatch_workgroups(full.0.div_ceil(GROUP), full.1.div_ceil(GROUP), 1);
            state.report.history_frames = 0;
        }
        let composited_view = composited.sampled.clone();
        let report = &mut state.report;
        report.dispatches += 1;
        report.composites += 1;
        report.size = out;
        if main_view {
            report.active = true;
            report.reason = None;
            report.last_error = None;
        }
        Some(composited_view)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_defaults_are_off_at_the_cutoff_at_half_resolution() {
        let s = RtReflectionsSettings::default();
        assert!(!s.on);
        assert_eq!(s.roughness_cutoff, 0.4);
        assert!(s.half_res);
        assert_eq!(s.validate(), Ok(()));
        let report = RtReflectionsReport::default();
        assert_eq!(report.reason, Some(RtReflectionsReason::Off));
        assert_eq!(report.dispatches, 0);
    }

    #[test]
    fn a_cutoff_outside_zero_to_one_is_refused() {
        for bad in [0.0, -0.1, 1.01, f32::NAN, f32::INFINITY] {
            let s = RtReflectionsSettings {
                roughness_cutoff: bad,
                ..RtReflectionsSettings::default()
            };
            let err = s.validate().expect_err("refused");
            assert_eq!(err.code(), "rt_invalid_cutoff");
        }
        let s = RtReflectionsSettings {
            roughness_cutoff: 1.0,
            ..RtReflectionsSettings::default()
        };
        assert_eq!(s.validate(), Ok(()));
    }

    #[test]
    fn half_resolution_rounds_up() {
        let half = RtReflectionsSettings::default();
        assert_eq!(half.output_size(193, 144), (97, 72));
        assert_eq!(half.output_size(1, 1), (1, 1));
        let full = RtReflectionsSettings {
            half_res: false,
            ..half
        };
        assert_eq!(full.output_size(193, 144), (193, 144));
    }

    #[test]
    fn without_ray_queries_the_frame_reports_rt_unsupported_first() {
        let f16 = RT_REFLECTIONS_FORMAT;
        let skip = frame_skip(false, false, false, wgpu::TextureFormat::Rgba8Unorm, true);
        assert_eq!(skip, Some(RtReflectionsReason::Unsupported));
        assert_eq!(skip.map(RtReflectionsReason::code), Some("rt_unsupported"));
        assert_eq!(
            frame_skip(true, false, true, f16, false),
            Some(RtReflectionsReason::NeedsLinearHdr)
        );
        assert_eq!(
            frame_skip(true, true, false, f16, false),
            Some(RtReflectionsReason::NeedsSingleSampleDepth)
        );
        assert_eq!(
            frame_skip(true, true, true, wgpu::TextureFormat::Rg11b10Ufloat, false),
            Some(RtReflectionsReason::HdrFormat)
        );
        assert_eq!(
            frame_skip(true, true, true, f16, true),
            Some(RtReflectionsReason::HeldFrame)
        );
        assert_eq!(frame_skip(true, true, true, f16, false), None);
    }

    #[test]
    fn reason_codes_are_lowercase_protocol_codes() {
        use RtReflectionsReason::*;
        for reason in [
            Off,
            Unsupported,
            NeedsLinearHdr,
            NeedsSingleSampleDepth,
            HdrFormat,
            HeldFrame,
            NoTlas,
            Failed,
        ] {
            let code = reason.code();
            assert!(code.starts_with("rt_"), "{code}");
            assert!(
                code.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
                "{code}"
            );
            assert!(!reason.message().is_empty());
        }
    }

    #[test]
    fn switching_off_releases_the_state_and_keeps_the_counters() {
        let mut state = RtReflectionsState::default();
        let on = RtReflectionsSettings {
            on: true,
            ..RtReflectionsSettings::default()
        };
        state.set_settings(on).expect("valid");
        assert_eq!(state.report.reason, None);
        assert!(state.wants_tlas(wgpu::Features::EXPERIMENTAL_RAY_QUERY));
        assert!(!state.wants_tlas(wgpu::Features::empty()));
        state.report.dispatches = 3;
        state
            .set_settings(RtReflectionsSettings::default())
            .expect("valid");
        assert_eq!(state.report.dispatches, 3);
        assert_eq!(state.report.reason, Some(RtReflectionsReason::Off));
        assert!(state.pipelines.is_none() && state.reflection.is_none());
        assert!(!state.wants_tlas(wgpu::Features::EXPERIMENTAL_RAY_QUERY));
        // A refused cutoff keeps the old settings.
        let bad = RtReflectionsSettings {
            roughness_cutoff: 2.0,
            ..on
        };
        assert!(state.set_settings(bad).is_err());
        assert_eq!(state.settings(), RtReflectionsSettings::default());
    }

    #[test]
    fn the_shader_validates_with_ray_queries() {
        let module = naga::front::wgsl::parse_str(RT_REFLECTIONS_WGSL).expect("parse");
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::RAY_QUERY,
        )
        .validate(&module)
        .expect("valid");
        for entry in ["trace_reflections", "composite_reflections"] {
            assert!(module.entry_points.iter().any(|e| e.name == entry), "{entry}");
        }
    }

    #[test]
    fn the_denoiser_is_on_by_default_and_its_entry_points_validate() {
        assert!(RtReflectionsSettings::default().denoise);
        let report = RtReflectionsReport::default();
        assert_eq!((report.denoise_dispatches, report.history_frames), (0, 0));
        let module = naga::front::wgsl::parse_str(RT_REFLECTIONS_WGSL).expect("parse");
        for entry in ["temporal_reflections", "atrous_reflections", "upsample_composite"] {
            assert!(module.entry_points.iter().any(|e| e.name == entry), "{entry}");
        }
        // mat4 x 2 + 5 vec4: the WGSL `DenoiseParams` block.
        assert_eq!(size_of::<DenoiseUniform>(), 208);
        // An odd number of a-trous iterations leaves the result in `color[0]`, which the
        // upsample and `RtReflectionsStage::Denoised` read.
        assert_eq!(ATROUS_STEPS.len() % 2, 1);
    }

    #[test]
    fn a_settings_change_starts_the_history_over() {
        let mut state = RtReflectionsState::default();
        let on = RtReflectionsSettings {
            on: true,
            ..RtReflectionsSettings::default()
        };
        state.set_settings(on).expect("valid");
        let camera = HistoryCamera {
            clip_from_world: Mat4::IDENTITY,
            eye: Vec3::ZERO,
            pre_exposure: 2.0,
        };
        state.history = Some(camera);
        state.report.history_frames = 7;
        // The same settings keep it.
        state.set_settings(on).expect("valid");
        assert_eq!(state.report.history_frames, 7);
        assert!(state.history.is_some());
        // The exposure ratio is this frame's over the history's.
        let next = HistoryCamera {
            pre_exposure: 4.0,
            ..camera
        };
        let (_, prev_eye, ratio) = state.history_inputs(&next);
        assert_eq!(prev_eye[3], 1.0);
        assert_eq!(ratio, 2.0);
        // Another cutoff does not.
        state
            .set_settings(RtReflectionsSettings {
                roughness_cutoff: 0.3,
                ..on
            })
            .expect("valid");
        assert_eq!(state.report.history_frames, 0);
        assert!(state.history.is_none());
        let (_, prev_eye, ratio) = state.history_inputs(&next);
        assert_eq!((prev_eye[3], ratio), (0.0, 1.0));
    }

    #[test]
    fn the_uniform_matches_the_wgsl_block_size() {
        // mat4 + 7 vec4: 16 * 4 + 7 * 16 bytes.
        assert_eq!(size_of::<RtReflectionsUniform>(), 176);
        assert_eq!(size_of::<HitMaterialGpu>(), 32);
    }

    /// ADR-10233: the profile's request applies on a change only, keeps the knobs, and leaves the
    /// agent's own switch alone until the profile changes again.
    #[test]
    fn the_profile_request_applies_on_a_change_only() {
        let mut renderer = FrameRenderer::new();
        assert!(!renderer.rt_reflections_profile_request());
        // The off default is no change.
        assert!(!renderer.sync_profile_rt_reflections(false));
        assert!(!renderer.rt_reflections().on);
        // A host's knobs stay when the profile switches the pass on.
        renderer
            .set_rt_reflections(RtReflectionsSettings {
                roughness_cutoff: 0.3,
                ..RtReflectionsSettings::default()
            })
            .expect("valid");
        assert!(renderer.sync_profile_rt_reflections(true));
        let on = renderer.rt_reflections();
        assert!(on.on);
        assert_eq!(on.roughness_cutoff, 0.3);
        assert!(renderer.extension_passes.graph_options().rt_reflections);
        // The agent turns it off: the unchanged request does not turn it back on.
        renderer
            .set_rt_reflections(RtReflectionsSettings { on: false, ..on })
            .expect("valid");
        for _ in 0..3 {
            assert!(!renderer.sync_profile_rt_reflections(true));
            assert!(!renderer.rt_reflections().on);
        }
        assert!(
            renderer.rt_reflections_profile_request(),
            "off keeps the request it saw"
        );
        // The profile drops it, then asks again: on again.
        assert!(!renderer.sync_profile_rt_reflections(false));
        assert!(renderer.sync_profile_rt_reflections(true));
        assert!(renderer.rt_reflections().on);
        // The agent's own on survives an unchanged off request, and the next change applies.
        assert!(renderer.sync_profile_rt_reflections(false));
        assert!(!renderer.extension_passes.graph_options().rt_reflections);
        renderer.set_rt_reflections(on).expect("valid");
        assert!(!renderer.sync_profile_rt_reflections(false));
        assert!(renderer.rt_reflections().on);
    }

    #[test]
    fn stage_readback_decodes_rgba32float_history_and_rgba16float_trace() {
        assert_eq!(stage_texel_bytes(RT_REFLECTIONS_FORMAT), 8);
        assert_eq!(stage_texel_bytes(wgpu::TextureFormat::Rgba32Float), 16);

        // Rgba32Float: 2x2 image with padded row stride; second moment exceeds f16 max (65504).
        let padded32 = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let mut buf32 = vec![0u8; (padded32 * 2) as usize];
        let expected32 = [
            [9.3_f32, 976.0, 952_576.0, 6.0],
            [12.5, 400.0, 160_000.0, 4.0],
            [0.0, 0.0, 0.0, 0.0],
            [5.25, 300.0, 90_000.0, 12.0],
        ];
        for y in 0..2usize {
            for x in 0..2usize {
                let offset = y * padded32 as usize + x * 16;
                for (c, v) in expected32[y * 2 + x].iter().enumerate() {
                    buf32[offset + c * 4..offset + (c + 1) * 4].copy_from_slice(&v.to_le_bytes());
                }
            }
        }
        let decoded32 = decode_stage_rows(&buf32, 2, 2, padded32, wgpu::TextureFormat::Rgba32Float);
        assert_eq!(decoded32, expected32);

        // Rgba16Float: 1x2 image with padded row stride; 1.0 = 0x3C00, 0.5 = 0x3800, 2.0 = 0x4000, 0.0 = 0x0000.
        let padded16 = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let mut buf16 = vec![0u8; (padded16 * 2) as usize];
        let row0: [u16; 4] = [0x3C00, 0x3800, 0x4000, 0x3C00];
        let row1: [u16; 4] = [0x0000, 0x3C00, 0x0000, 0x3800];
        for (c, bits) in row0.iter().enumerate() {
            buf16[c * 2..(c + 1) * 2].copy_from_slice(&bits.to_le_bytes());
        }
        for (c, bits) in row1.iter().enumerate() {
            let off = padded16 as usize + c * 2;
            buf16[off..off + 2].copy_from_slice(&bits.to_le_bytes());
        }
        let decoded16 = decode_stage_rows(&buf16, 1, 2, padded16, RT_REFLECTIONS_FORMAT);
        assert_eq!(decoded16, vec![[1.0, 0.5, 2.0, 1.0], [0.0, 1.0, 0.0, 0.5]]);
    }
}
