// SPDX-License-Identifier: MPL-2.0
//! Browser backend, tier and pass selection (spec 141 § 3, ADR-11410).
//!
//! Selection is a pure function of the probed adapter ([`WebCapabilities`]) and the game's
//! request ([`WebRenderRequest`]). Availability is probed, never inferred from a browser name
//! or version. The result ([`WebRenderPlan`]) names the backend that was requested and the one
//! actually obtained, the tier, every pass that runs, and every pass that does not, with the
//! missing capability and the CPU or baked substitute that keeps the game playable. The plan is
//! made before any GPU resource is allocated, so a disabled pass never allocates.

use serde::Serialize;

use super::{LOW_SHADERS, LOW_SHADOW_CASCADES, MAX_LOW_JOINTS, MAX_LOW_LIGHTS};

/// A browser graphics API wgpu can drive.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WebBackend {
    /// The browser's WebGPU implementation (`navigator.gpu`).
    WebGpu,
    /// WebGL2 through wgpu's GL backend; WGSL is translated to GLSL ES 3.00 by Naga.
    WebGl2,
}

impl WebBackend {
    /// Stable name for reports: `webgpu` or `webgl2`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::WebGpu => "webgpu",
            Self::WebGl2 => "webgl2",
        }
    }

    /// The wgpu instance backends to create for an attempt on this API. Each attempt uses a
    /// fresh instance and a fresh canvas context: a canvas that handed out a `webgpu` context
    /// cannot later hand out a `webgl2` one.
    #[must_use]
    pub fn wgpu_backends(self) -> wgpu::Backends {
        match self {
            Self::WebGpu => wgpu::Backends::BROWSER_WEBGPU,
            Self::WebGl2 => wgpu::Backends::GL,
        }
    }
}

/// A browser quality tier (spec 141 § 3 table).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WebTier {
    /// WebGL2: forward raster, CPU culling and draw lists, uniform lights, baked lighting.
    Low,
    /// WebGPU: storage-buffer and compute paths where the limits fit.
    Standard,
    /// WebGPU, opt-in: compute VFX, temporal reconstruction, larger budgets.
    High,
}

impl WebTier {
    /// Stable name: `low`, `standard` or `high`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Standard => "standard",
            Self::High => "high",
        }
    }

    /// The engine's GPU residency accounting limit for the tier, in bytes (an engine policy,
    /// not a queried VRAM amount).
    #[must_use]
    pub fn residency_budget_bytes(self) -> u64 {
        const MIB: u64 = 1 << 20;
        match self {
            Self::Low => 256 * MIB,
            Self::Standard => 384 * MIB,
            Self::High => 512 * MIB,
        }
    }

    /// The tier's acceptance resolution `(width, height)` and frame-rate target. These are
    /// product targets for measured runs, never test assertions.
    #[must_use]
    pub fn target(self) -> (u32, u32, u32) {
        match self {
            Self::Low => (1280, 720, 30),
            Self::Standard => (1280, 720, 60),
            Self::High => (1920, 1080, 60),
        }
    }

    /// Directional shadow cascades the tier renders.
    #[must_use]
    pub fn shadow_cascades(self) -> u32 {
        match self {
            Self::Low => LOW_SHADOW_CASCADES,
            Self::Standard => 3,
            Self::High => 4,
        }
    }

    /// Punctual lights a forward draw evaluates.
    #[must_use]
    pub fn max_lights(self) -> u32 {
        match self {
            Self::Low => MAX_LOW_LIGHTS,
            Self::Standard => 64,
            Self::High => 256,
        }
    }
}

/// A device capability a pass needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PassRequirement {
    /// Compute shaders with a nonzero workgroup limit.
    Compute,
    /// Read/write storage buffers in some stage.
    StorageBuffers,
    /// Storage buffers readable from the vertex stage.
    VertexStorage,
    /// Storage textures.
    StorageTextures,
    /// `draw_indirect` / `dispatch_indirect`.
    IndirectDraw,
    /// A renderable, blendable `Rgba16Float` target.
    HdrRenderTarget,
    /// Cube-map array textures.
    CubeArrays,
    /// Filtering of 32-bit float textures.
    Float32Filter,
    /// GPU timestamp queries.
    TimestampQuery,
    /// 4× multisampling of the swapchain-compatible color format.
    Msaa4,
    /// Texture binding arrays (bindless).
    BindingArrays,
    /// Hardware ray queries. Never met in a browser: no browser exposes them, and this module
    /// makes no ray-tracing claim on the web.
    RayQuery,
}

impl PassRequirement {
    /// Stable name for reports.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Compute => "compute",
            Self::StorageBuffers => "storage_buffers",
            Self::VertexStorage => "vertex_storage",
            Self::StorageTextures => "storage_textures",
            Self::IndirectDraw => "indirect_draw",
            Self::HdrRenderTarget => "hdr_render_target",
            Self::CubeArrays => "cube_arrays",
            Self::Float32Filter => "float32_filter",
            Self::TimestampQuery => "timestamp_query",
            Self::Msaa4 => "msaa4",
            Self::BindingArrays => "binding_arrays",
            Self::RayQuery => "ray_query",
        }
    }

    /// Whether `caps` provides this capability.
    #[must_use]
    pub fn met_by(self, caps: &WebCapabilities) -> bool {
        let l = &caps.limits;
        match self {
            Self::Compute => {
                caps.downlevel.contains(wgpu::DownlevelFlags::COMPUTE_SHADERS)
                    && l.max_compute_workgroups_per_dimension > 0
                    && l.max_compute_invocations_per_workgroup > 0
            }
            Self::StorageBuffers => {
                l.max_storage_buffers_per_shader_stage > 0 && l.max_storage_buffer_binding_size > 0
            }
            Self::VertexStorage => {
                Self::StorageBuffers.met_by(caps)
                    && caps.downlevel.contains(wgpu::DownlevelFlags::VERTEX_STORAGE)
            }
            Self::StorageTextures => l.max_storage_textures_per_shader_stage > 0,
            Self::IndirectDraw => caps.downlevel.contains(wgpu::DownlevelFlags::INDIRECT_EXECUTION),
            Self::HdrRenderTarget => caps.hdr_render_target,
            Self::CubeArrays => caps.downlevel.contains(wgpu::DownlevelFlags::CUBE_ARRAY_TEXTURES),
            Self::Float32Filter => caps.features.contains(wgpu::Features::FLOAT32_FILTERABLE),
            Self::TimestampQuery => caps.features.contains(wgpu::Features::TIMESTAMP_QUERY),
            Self::Msaa4 => caps.msaa4,
            Self::BindingArrays => caps.features.contains(wgpu::Features::TEXTURE_BINDING_ARRAY),
            Self::RayQuery => false,
        }
    }
}

/// What a browser adapter/device can do, probed (never inferred from a browser name).
#[derive(Clone, Debug, PartialEq)]
pub struct WebCapabilities {
    /// The API the adapter came from.
    pub backend: WebBackend,
    /// Optional features the adapter offers.
    pub features: wgpu::Features,
    /// The adapter's limits.
    pub limits: wgpu::Limits,
    /// Where the adapter falls short of WebGPU (GL reports most of these missing).
    pub downlevel: wgpu::DownlevelFlags,
    /// `Rgba16Float` is renderable and blendable.
    pub hdr_render_target: bool,
    /// `Rgba8UnormSrgb` supports 4× multisampling.
    pub msaa4: bool,
}

impl WebCapabilities {
    /// Probe a real adapter obtained on `backend`.
    #[must_use]
    pub fn from_adapter(backend: WebBackend, adapter: &wgpu::Adapter) -> Self {
        let hdr = adapter.get_texture_format_features(wgpu::TextureFormat::Rgba16Float);
        let ldr = adapter.get_texture_format_features(wgpu::TextureFormat::Rgba8UnormSrgb);
        Self {
            backend,
            features: adapter.features(),
            limits: adapter.limits(),
            downlevel: adapter.get_downlevel_capabilities().flags,
            hdr_render_target: hdr
                .allowed_usages
                .contains(wgpu::TextureUsages::RENDER_ATTACHMENT)
                && hdr.flags.contains(wgpu::TextureFormatFeatureFlags::BLENDABLE),
            msaa4: ldr.flags.sample_count_supported(4),
        }
    }

    /// The guaranteed WebGL2 floor: wgpu's WebGL2 downlevel limits, no downlevel flags, no
    /// optional features, no float render targets, no MSAA. Used to force downlevel limits in
    /// tests and to check that a device is not below what WebGL2 guarantees.
    #[must_use]
    pub fn webgl2_floor() -> Self {
        Self {
            backend: WebBackend::WebGl2,
            features: wgpu::Features::empty(),
            limits: wgpu::Limits::downlevel_webgl2_defaults(),
            downlevel: wgpu::DownlevelFlags::empty(),
            hdr_render_target: false,
            msaa4: false,
        }
    }

    /// A WebGPU adapter with the specification's default limits and no optional features: what
    /// every conforming browser WebGPU device offers.
    #[must_use]
    pub fn webgpu_baseline() -> Self {
        Self {
            backend: WebBackend::WebGpu,
            features: wgpu::Features::empty(),
            limits: wgpu::Limits::defaults(),
            downlevel: wgpu::DownlevelFlags::compliant(),
            hdr_render_target: true,
            msaa4: true,
        }
    }

    /// The same capabilities clamped to the WebGL2 floor: limits are the per-field minimum,
    /// downlevel flags and features are intersected. This is how a test forces downlevel
    /// limits on a stronger device.
    #[must_use]
    pub fn clamped_to_webgl2(&self) -> Self {
        let floor = Self::webgl2_floor();
        Self {
            backend: WebBackend::WebGl2,
            features: self.features & floor.features,
            limits: self
                .limits
                .clone()
                .using_resolution(floor.limits.clone())
                .min_with(&floor.limits),
            downlevel: self.downlevel & floor.downlevel,
            hdr_render_target: false,
            msaa4: self.msaa4 && floor.msaa4,
        }
    }

    /// The first reason this device is below the guaranteed WebGL2 floor, if any. A device that
    /// reports less than WebGL2 guarantees is refused rather than half-rendered.
    #[must_use]
    pub fn below_floor(&self) -> Option<&'static str> {
        let l = &self.limits;
        let f = wgpu::Limits::downlevel_webgl2_defaults();
        if l.max_texture_dimension_2d < f.max_texture_dimension_2d {
            Some("max_texture_dimension_2d")
        } else if l.max_uniform_buffer_binding_size < f.max_uniform_buffer_binding_size {
            Some("max_uniform_buffer_binding_size")
        } else if l.max_uniform_buffers_per_shader_stage < f.max_uniform_buffers_per_shader_stage {
            Some("max_uniform_buffers_per_shader_stage")
        } else if l.max_sampled_textures_per_shader_stage < f.max_sampled_textures_per_shader_stage {
            Some("max_sampled_textures_per_shader_stage")
        } else if l.max_vertex_attributes < f.max_vertex_attributes {
            Some("max_vertex_attributes")
        } else if l.max_color_attachments < f.max_color_attachments {
            Some("max_color_attachments")
        } else if l.max_bind_groups < f.max_bind_groups {
            Some("max_bind_groups")
        } else {
            None
        }
    }
}

/// Per-field minimum of two limit sets (the `using_resolution` call above only takes the
/// resolution fields; this takes the rest).
trait MinWith {
    fn min_with(self, other: &wgpu::Limits) -> wgpu::Limits;
}

impl MinWith for wgpu::Limits {
    fn min_with(self, o: &wgpu::Limits) -> wgpu::Limits {
        wgpu::Limits {
            max_bind_groups: self.max_bind_groups.min(o.max_bind_groups),
            max_sampled_textures_per_shader_stage: self
                .max_sampled_textures_per_shader_stage
                .min(o.max_sampled_textures_per_shader_stage),
            max_samplers_per_shader_stage: self
                .max_samplers_per_shader_stage
                .min(o.max_samplers_per_shader_stage),
            max_storage_buffers_per_shader_stage: self
                .max_storage_buffers_per_shader_stage
                .min(o.max_storage_buffers_per_shader_stage),
            max_storage_textures_per_shader_stage: self
                .max_storage_textures_per_shader_stage
                .min(o.max_storage_textures_per_shader_stage),
            max_uniform_buffers_per_shader_stage: self
                .max_uniform_buffers_per_shader_stage
                .min(o.max_uniform_buffers_per_shader_stage),
            max_uniform_buffer_binding_size: self
                .max_uniform_buffer_binding_size
                .min(o.max_uniform_buffer_binding_size),
            max_storage_buffer_binding_size: self
                .max_storage_buffer_binding_size
                .min(o.max_storage_buffer_binding_size),
            max_dynamic_storage_buffers_per_pipeline_layout: self
                .max_dynamic_storage_buffers_per_pipeline_layout
                .min(o.max_dynamic_storage_buffers_per_pipeline_layout),
            max_vertex_buffers: self.max_vertex_buffers.min(o.max_vertex_buffers),
            max_vertex_attributes: self.max_vertex_attributes.min(o.max_vertex_attributes),
            max_vertex_buffer_array_stride: self
                .max_vertex_buffer_array_stride
                .min(o.max_vertex_buffer_array_stride),
            max_color_attachments: self.max_color_attachments.min(o.max_color_attachments),
            max_compute_workgroup_storage_size: self
                .max_compute_workgroup_storage_size
                .min(o.max_compute_workgroup_storage_size),
            max_compute_invocations_per_workgroup: self
                .max_compute_invocations_per_workgroup
                .min(o.max_compute_invocations_per_workgroup),
            max_compute_workgroup_size_x: self
                .max_compute_workgroup_size_x
                .min(o.max_compute_workgroup_size_x),
            max_compute_workgroup_size_y: self
                .max_compute_workgroup_size_y
                .min(o.max_compute_workgroup_size_y),
            max_compute_workgroup_size_z: self
                .max_compute_workgroup_size_z
                .min(o.max_compute_workgroup_size_z),
            max_compute_workgroups_per_dimension: self
                .max_compute_workgroups_per_dimension
                .min(o.max_compute_workgroups_per_dimension),
            max_buffer_size: self.max_buffer_size.min(o.max_buffer_size),
            ..self
        }
    }
}

/// The CPU or baked substitute that replaces a disabled pass. Every substitute keeps gameplay
/// intact; the ones marked by [`PassFallback::simulates_on_cpu`] run the same simulation on the
/// CPU with reduced visual density.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PassFallback {
    /// Frustum and distance culling on the CPU.
    CpuCulling,
    /// Draw lists built on the CPU and issued as direct draws (vertex-buffer instances).
    CpuDrawLists,
    /// Skinning from a bounded uniform joint palette; meshes over the bound are split at cook
    /// time or skinned on the CPU.
    UniformPaletteSkinning,
    /// Morph targets blended on the CPU (or baked variants).
    CpuMorphTargets,
    /// Particles simulated on the CPU with a capped count, drawn as instanced quads.
    CappedCpuParticles,
    /// Procedural geometry replaced by meshes baked at cook time.
    PrebakedMeshes,
    /// Cluster/visibility-buffer geometry replaced by conventional LOD meshes baked at cook time.
    ConventionalLodMeshes,
    /// A fixed uniform array of punctual lights per draw.
    BoundedUniformLights,
    /// Lightmaps and SH probes baked at cook time.
    BakedLightmapsProbes,
    /// Ambient occlusion baked into lightmaps/vertex data.
    BakedAmbientOcclusion,
    /// SDR target with the tone map applied in the forward fragment shader.
    FragmentToneMapSdr,
    /// A fixed number of directional shadow cascades in one depth atlas.
    FixedShadowCascades,
    /// A fullscreen edge-detecting anti-aliasing filter.
    EdgeAa,
    /// Analytic height fog evaluated in the forward shader.
    AnalyticFog,
    /// Transparent draws sorted back to front on the CPU.
    SortedTransparency,
    /// A forward water material (normal maps, Fresnel, depth tint) instead of simulated water.
    ForwardWaterMaterial,
    /// Fully resident mip chains within the tier's residency budget, top mips dropped at cook.
    ResidentMipChains,
    /// No GPU pass timing; CPU frame intervals still recorded.
    NoGpuTiming,
}

impl PassFallback {
    /// Stable name for reports.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::CpuCulling => "cpu_culling",
            Self::CpuDrawLists => "cpu_draw_lists",
            Self::UniformPaletteSkinning => "uniform_palette_skinning",
            Self::CpuMorphTargets => "cpu_morph_targets",
            Self::CappedCpuParticles => "capped_cpu_particles",
            Self::PrebakedMeshes => "prebaked_meshes",
            Self::ConventionalLodMeshes => "conventional_lod_meshes",
            Self::BoundedUniformLights => "bounded_uniform_lights",
            Self::BakedLightmapsProbes => "baked_lightmaps_probes",
            Self::BakedAmbientOcclusion => "baked_ambient_occlusion",
            Self::FragmentToneMapSdr => "fragment_tone_map_sdr",
            Self::FixedShadowCascades => "fixed_shadow_cascades",
            Self::EdgeAa => "edge_aa",
            Self::AnalyticFog => "analytic_fog",
            Self::SortedTransparency => "sorted_transparency",
            Self::ForwardWaterMaterial => "forward_water_material",
            Self::ResidentMipChains => "resident_mip_chains",
            Self::NoGpuTiming => "no_gpu_timing",
        }
    }

    /// The substitute runs the pass's simulation on the CPU (so gameplay that reads it, such as
    /// skinned attachment points or particle spawn events, keeps working).
    #[must_use]
    pub fn simulates_on_cpu(self) -> bool {
        matches!(
            self,
            Self::CpuCulling
                | Self::CpuDrawLists
                | Self::UniformPaletteSkinning
                | Self::CpuMorphTargets
                | Self::CappedCpuParticles
        )
    }

    /// The Low-tier shader entry points (`file:entry`) the substitute draws with, if it draws.
    #[must_use]
    pub fn shader_entries(self) -> &'static [&'static str] {
        match self {
            Self::UniformPaletteSkinning => &["web_low_forward.wgsl:vs_skinned"],
            Self::SortedTransparency => &["web_low_forward.wgsl:fs_transparent"],
            Self::ForwardWaterMaterial => &["web_low_forward.wgsl:fs_water"],
            Self::FixedShadowCascades => &[
                "web_low_forward.wgsl:vs_shadow",
                "web_low_forward.wgsl:fs_shadow",
                "web_low_forward.wgsl:vs_shadow_masked",
                "web_low_forward.wgsl:fs_shadow_masked",
                "web_low_forward.wgsl:vs_shadow_skinned",
                "web_low_forward.wgsl:vs_shadow_skinned_masked",
            ],
            Self::EdgeAa => &["web_low_post.wgsl:vs_fullscreen", "web_low_post.wgsl:fs_edge_aa"],
            Self::CappedCpuParticles => &["web_low_forward.wgsl:fs_transparent"],
            _ => &[],
        }
    }
}

/// A render pass the browser renderer may run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WebPass {
    /// Forward raster of opaque and masked geometry. Always on.
    ForwardRaster,
    /// Directional shadow cascades. Always on; the count is per tier.
    ShadowCascades,
    /// GPU frustum/occlusion culling (compute).
    GpuCulling,
    /// GPU-written indirect draws.
    IndirectDraws,
    /// Cluster / visibility-buffer geometry.
    VisbufferGeometry,
    /// Skinning in a compute pass from storage buffers.
    ComputeSkinning,
    /// Morph targets in a compute pass.
    GpuMorphTargets,
    /// GPU-simulated particles (compute VFX).
    GpuParticles,
    /// GPU procedural geometry generation.
    GpuProceduralGeometry,
    /// Clustered light culling (compute + storage).
    ClusteredLights,
    /// Dynamic global illumination (probe tracing, screen-space GI, reservoir resampling).
    DynamicGi,
    /// Screen-space ambient occlusion.
    ScreenSpaceAo,
    /// Internal HDR scene target with a separate tone-map pass.
    HdrInternal,
    /// Virtual (paged) shadow maps.
    PagedShadows,
    /// Temporal reconstruction / upscaling.
    TemporalReconstruction,
    /// 4× MSAA of the forward target.
    Msaa4,
    /// GPU sparse volumes (froxel fog, volumetric clouds).
    SparseVolumes,
    /// Hardware ray tracing / path tracing.
    RayTracing,
    /// Order-independent transparency.
    OrderIndependentTransparency,
    /// Simulated water surface (FFT/compute).
    WaterSimulation,
    /// GPU timestamp queries for per-pass timing.
    GpuTimestamps,
    /// Virtual texture paging.
    VirtualTexturePaging,
}

impl WebPass {
    /// Every pass, in report order.
    pub const ALL: [WebPass; 22] = [
        Self::ForwardRaster,
        Self::ShadowCascades,
        Self::GpuCulling,
        Self::IndirectDraws,
        Self::VisbufferGeometry,
        Self::ComputeSkinning,
        Self::GpuMorphTargets,
        Self::GpuParticles,
        Self::GpuProceduralGeometry,
        Self::ClusteredLights,
        Self::DynamicGi,
        Self::ScreenSpaceAo,
        Self::HdrInternal,
        Self::PagedShadows,
        Self::TemporalReconstruction,
        Self::Msaa4,
        Self::SparseVolumes,
        Self::RayTracing,
        Self::OrderIndependentTransparency,
        Self::WaterSimulation,
        Self::GpuTimestamps,
        Self::VirtualTexturePaging,
    ];

    /// Stable name for reports.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::ForwardRaster => "forward_raster",
            Self::ShadowCascades => "shadow_cascades",
            Self::GpuCulling => "gpu_culling",
            Self::IndirectDraws => "indirect_draws",
            Self::VisbufferGeometry => "visbuffer_geometry",
            Self::ComputeSkinning => "compute_skinning",
            Self::GpuMorphTargets => "gpu_morph_targets",
            Self::GpuParticles => "gpu_particles",
            Self::GpuProceduralGeometry => "gpu_procedural_geometry",
            Self::ClusteredLights => "clustered_lights",
            Self::DynamicGi => "dynamic_gi",
            Self::ScreenSpaceAo => "screen_space_ao",
            Self::HdrInternal => "hdr_internal",
            Self::PagedShadows => "paged_shadows",
            Self::TemporalReconstruction => "temporal_reconstruction",
            Self::Msaa4 => "msaa4",
            Self::SparseVolumes => "sparse_volumes",
            Self::RayTracing => "ray_tracing",
            Self::OrderIndependentTransparency => "order_independent_transparency",
            Self::WaterSimulation => "water_simulation",
            Self::GpuTimestamps => "gpu_timestamps",
            Self::VirtualTexturePaging => "virtual_texture_paging",
        }
    }

    /// Capabilities the pass needs on the device.
    #[must_use]
    pub fn requirements(self) -> &'static [PassRequirement] {
        use PassRequirement as R;
        match self {
            Self::ForwardRaster | Self::ShadowCascades | Self::ScreenSpaceAo => &[],
            Self::GpuCulling => &[R::Compute, R::StorageBuffers],
            Self::IndirectDraws => &[R::IndirectDraw, R::StorageBuffers],
            Self::VisbufferGeometry => &[R::Compute, R::StorageBuffers, R::IndirectDraw, R::VertexStorage],
            Self::ComputeSkinning | Self::GpuMorphTargets | Self::GpuProceduralGeometry => {
                &[R::Compute, R::StorageBuffers]
            }
            Self::GpuParticles => &[R::Compute, R::StorageBuffers, R::IndirectDraw],
            Self::ClusteredLights => &[R::Compute, R::StorageBuffers],
            Self::DynamicGi => &[R::Compute, R::StorageTextures, R::StorageBuffers],
            Self::HdrInternal => &[R::HdrRenderTarget],
            Self::PagedShadows => &[R::Compute, R::StorageBuffers, R::StorageTextures, R::IndirectDraw],
            Self::TemporalReconstruction => &[R::HdrRenderTarget, R::Compute],
            Self::Msaa4 => &[R::Msaa4],
            Self::SparseVolumes => &[R::Compute, R::StorageTextures],
            Self::RayTracing => &[R::RayQuery],
            Self::OrderIndependentTransparency => &[R::StorageBuffers, R::HdrRenderTarget],
            Self::WaterSimulation => &[R::Compute, R::StorageTextures],
            Self::GpuTimestamps => &[R::TimestampQuery],
            Self::VirtualTexturePaging => &[R::Compute, R::StorageBuffers, R::StorageTextures],
        }
    }

    /// The lowest tier the pass runs on; `None` for passes no browser tier runs (their baked or
    /// sorted substitute is always used on the web).
    #[must_use]
    pub fn min_tier(self) -> Option<WebTier> {
        match self {
            Self::ForwardRaster | Self::ShadowCascades | Self::Msaa4 => Some(WebTier::Low),
            Self::GpuCulling
            | Self::IndirectDraws
            | Self::ComputeSkinning
            | Self::GpuMorphTargets
            | Self::ClusteredLights
            | Self::ScreenSpaceAo
            | Self::HdrInternal
            | Self::WaterSimulation
            | Self::GpuTimestamps => Some(WebTier::Standard),
            Self::GpuParticles | Self::GpuProceduralGeometry | Self::TemporalReconstruction => {
                Some(WebTier::High)
            }
            Self::VisbufferGeometry
            | Self::DynamicGi
            | Self::PagedShadows
            | Self::SparseVolumes
            | Self::RayTracing
            | Self::OrderIndependentTransparency
            | Self::VirtualTexturePaging => None,
        }
    }

    /// The substitute used when the pass does not run; `None` for the always-on passes.
    #[must_use]
    pub fn fallback(self) -> Option<PassFallback> {
        use PassFallback as F;
        match self {
            Self::ForwardRaster | Self::ShadowCascades => None,
            Self::GpuCulling => Some(F::CpuCulling),
            Self::IndirectDraws => Some(F::CpuDrawLists),
            Self::VisbufferGeometry => Some(F::ConventionalLodMeshes),
            Self::ComputeSkinning => Some(F::UniformPaletteSkinning),
            Self::GpuMorphTargets => Some(F::CpuMorphTargets),
            Self::GpuParticles => Some(F::CappedCpuParticles),
            Self::GpuProceduralGeometry => Some(F::PrebakedMeshes),
            Self::ClusteredLights => Some(F::BoundedUniformLights),
            Self::DynamicGi | Self::RayTracing => Some(F::BakedLightmapsProbes),
            Self::ScreenSpaceAo => Some(F::BakedAmbientOcclusion),
            Self::HdrInternal => Some(F::FragmentToneMapSdr),
            Self::PagedShadows => Some(F::FixedShadowCascades),
            Self::TemporalReconstruction | Self::Msaa4 => Some(F::EdgeAa),
            Self::SparseVolumes => Some(F::AnalyticFog),
            Self::OrderIndependentTransparency => Some(F::SortedTransparency),
            Self::WaterSimulation => Some(F::ForwardWaterMaterial),
            Self::GpuTimestamps => Some(F::NoGpuTiming),
            Self::VirtualTexturePaging => Some(F::ResidentMipChains),
        }
    }
}

/// Why a pass does not run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WebDisabledPass {
    /// The pass.
    pub pass: WebPass,
    /// `requirement_missing` (the device lacks a capability), `above_tier` (the selected tier
    /// does not run it) or `not_on_web` (no browser tier runs it).
    pub reason: &'static str,
    /// The device capabilities that were missing (empty unless `requirement_missing`).
    pub missing: Vec<PassRequirement>,
    /// What replaces it.
    pub fallback: PassFallback,
}

/// What the game asks of the browser renderer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WebRenderRequest {
    /// The API to try first (WebGPU unless the game or a test says otherwise).
    pub preferred: WebBackend,
    /// Use only `preferred`: no fallback attempt (tests force WebGL2 this way).
    pub forced: bool,
    /// The player opted into the High tier (it is never selected automatically).
    pub allow_high: bool,
}

impl Default for WebRenderRequest {
    fn default() -> Self {
        Self {
            preferred: WebBackend::WebGpu,
            forced: false,
            allow_high: false,
        }
    }
}

impl WebRenderRequest {
    /// A request that forces WebGL2 (the Low tier), with no WebGPU attempt.
    #[must_use]
    pub fn forced_webgl2() -> Self {
        Self {
            preferred: WebBackend::WebGl2,
            forced: true,
            allow_high: false,
        }
    }
}

/// The backends to attempt, in order, each with a fresh instance and canvas context.
#[must_use]
pub fn backend_attempts(request: WebRenderRequest) -> Vec<WebBackend> {
    match (request.preferred, request.forced) {
        (backend, true) => vec![backend],
        (WebBackend::WebGpu, false) => vec![WebBackend::WebGpu, WebBackend::WebGl2],
        (WebBackend::WebGl2, false) => vec![WebBackend::WebGl2],
    }
}

/// The browser renderer could not start. `code` is part of the agent protocol (lowercase ascii,
/// documented in `book/agents/web-games.md`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, thiserror::Error)]
#[error("{code}: {message}")]
pub struct WebRenderRefusal {
    /// `web_no_gpu`, `web_below_webgl2_floor` or `web_backend_mismatch`.
    pub code: &'static str,
    /// A readable explanation for the player and the log.
    pub message: String,
}

/// The selected browser renderer configuration, made before any resource is allocated.
#[derive(Clone, Debug, PartialEq)]
pub struct WebRenderPlan {
    /// The API the game asked for first.
    pub requested_backend: WebBackend,
    /// The request forbade a fallback.
    pub forced: bool,
    /// The API actually in use.
    pub backend: WebBackend,
    /// The selected tier.
    pub tier: WebTier,
    /// Passes that run, in [`WebPass::ALL`] order.
    pub enabled: Vec<WebPass>,
    /// Passes that do not run, with their substitutes.
    pub disabled: Vec<WebDisabledPass>,
    /// Shader variants the plan draws with (`file:entry` for the Low set; `engine:<pass>` for an
    /// engine pass on WebGPU).
    pub shader_variants: Vec<String>,
    /// MSAA sample count of the forward target (1 or 4).
    pub msaa_samples: u32,
    /// Directional shadow cascades.
    pub shadow_cascades: u32,
    /// Punctual lights per forward draw.
    pub max_lights: u32,
    /// Joints addressable by a uniform-palette skinned draw, when skinning uses the palette.
    pub uniform_palette_joints: Option<u32>,
    /// The device's uniform binding limit (bytes) that draws must fit.
    pub uniform_binding_limit: u64,
    /// GPU residency accounting limit (bytes).
    pub residency_budget_bytes: u64,
}

impl WebRenderPlan {
    /// Whether `pass` runs.
    #[must_use]
    pub fn runs(&self, pass: WebPass) -> bool {
        self.enabled.contains(&pass)
    }

    /// The disabled-pass record for `pass`, if it does not run.
    #[must_use]
    pub fn disabled(&self, pass: WebPass) -> Option<&WebDisabledPass> {
        self.disabled.iter().find(|d| d.pass == pass)
    }

    /// The agent-facing status (spec 141 § 3: selected tier, disabled passes, shader variants).
    #[must_use]
    pub fn status(&self) -> WebRenderStatus {
        WebRenderStatus {
            requested_backend: self.requested_backend.name(),
            backend: self.backend.name(),
            forced_backend: self.forced,
            tier: self.tier.name(),
            enabled_passes: self.enabled.iter().map(|p| p.name()).collect(),
            disabled_passes: self
                .disabled
                .iter()
                .map(|d| WebDisabledPassStatus {
                    pass: d.pass.name(),
                    reason: d.reason,
                    missing: d.missing.iter().map(|m| m.name()).collect(),
                    fallback: d.fallback.name(),
                })
                .collect(),
            shader_variants: self.shader_variants.clone(),
            msaa_samples: self.msaa_samples,
            shadow_cascades: self.shadow_cascades,
            max_lights: self.max_lights,
            uniform_palette_joints: self.uniform_palette_joints,
            residency_budget_bytes: self.residency_budget_bytes,
        }
    }
}

/// One disabled pass in [`WebRenderStatus`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WebDisabledPassStatus {
    /// Pass name.
    pub pass: &'static str,
    /// `requirement_missing`, `above_tier` or `not_on_web`.
    pub reason: &'static str,
    /// Missing capability names.
    pub missing: Vec<&'static str>,
    /// Substitute name.
    pub fallback: &'static str,
}

/// The browser renderer's agent status (`web.render_status`, `book/agents/web-games.md`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WebRenderStatus {
    /// `webgpu` or `webgl2`: what the game asked for first.
    pub requested_backend: &'static str,
    /// `webgpu` or `webgl2`: what runs.
    pub backend: &'static str,
    /// The request forbade a fallback.
    pub forced_backend: bool,
    /// `low`, `standard` or `high`.
    pub tier: &'static str,
    /// Passes that run.
    pub enabled_passes: Vec<&'static str>,
    /// Passes that do not run, with reasons and substitutes.
    pub disabled_passes: Vec<WebDisabledPassStatus>,
    /// Shader variants in use.
    pub shader_variants: Vec<String>,
    /// MSAA samples.
    pub msaa_samples: u32,
    /// Shadow cascades.
    pub shadow_cascades: u32,
    /// Lights per forward draw.
    pub max_lights: u32,
    /// Uniform-palette joint bound, when skinning uses the palette.
    pub uniform_palette_joints: Option<u32>,
    /// Residency accounting limit in bytes.
    pub residency_budget_bytes: u64,
}

/// Choose the tier and passes for a probed device.
///
/// # Errors
///
/// [`WebRenderRefusal`] with `web_below_webgl2_floor` when the device reports less than WebGL2
/// guarantees, or `web_backend_mismatch` when a forced request got a device of another API.
pub fn select_web_plan(
    request: WebRenderRequest,
    caps: &WebCapabilities,
) -> Result<WebRenderPlan, WebRenderRefusal> {
    if request.forced && caps.backend != request.preferred {
        return Err(WebRenderRefusal {
            code: "web_backend_mismatch",
            message: format!(
                "the request forced {} but the device came from {}",
                request.preferred.name(),
                caps.backend.name()
            ),
        });
    }
    if let Some(limit) = caps.below_floor() {
        return Err(WebRenderRefusal {
            code: "web_below_webgl2_floor",
            message: format!(
                "the {} device reports {limit} below the WebGL2 guarantee; the game cannot render",
                caps.backend.name()
            ),
        });
    }
    let tier = match caps.backend {
        WebBackend::WebGl2 => WebTier::Low,
        WebBackend::WebGpu if request.allow_high => WebTier::High,
        WebBackend::WebGpu => WebTier::Standard,
    };
    let mut enabled = Vec::new();
    let mut disabled = Vec::new();
    for pass in WebPass::ALL {
        let missing: Vec<PassRequirement> = pass
            .requirements()
            .iter()
            .copied()
            .filter(|r| !r.met_by(caps))
            .collect();
        let verdict = match pass.min_tier() {
            None => Some(("not_on_web", Vec::new())),
            Some(min) if tier < min => Some(("above_tier", Vec::new())),
            Some(_) if !missing.is_empty() => Some(("requirement_missing", missing)),
            Some(_) => None,
        };
        match (verdict, pass.fallback()) {
            (None, _) => enabled.push(pass),
            (Some((reason, missing)), Some(fallback)) => disabled.push(WebDisabledPass {
                pass,
                reason,
                missing,
                fallback,
            }),
            // An always-on pass whose requirements are unmet cannot happen: they need nothing.
            (Some(_), None) => enabled.push(pass),
        }
    }
    let msaa_samples = if enabled.contains(&WebPass::Msaa4) { 4 } else { 1 };
    let uses_palette = disabled
        .iter()
        .any(|d| d.fallback == PassFallback::UniformPaletteSkinning);
    let mut shader_variants: Vec<String> = Vec::new();
    if tier == WebTier::Low {
        for base in ["vs_static", "fs_opaque", "fs_masked"] {
            shader_variants.push(format!("web_low_forward.wgsl:{base}"));
        }
        for d in &disabled {
            for entry in d.fallback.shader_entries() {
                shader_variants.push((*entry).to_string());
            }
        }
    } else {
        for pass in &enabled {
            shader_variants.push(format!("engine:{}", pass.name()));
        }
        for d in &disabled {
            for entry in d.fallback.shader_entries() {
                shader_variants.push((*entry).to_string());
            }
        }
    }
    shader_variants.sort();
    shader_variants.dedup();
    debug_assert!(
        shader_variants
            .iter()
            .all(|v| v.starts_with("engine:") || low_entry_exists(v))
    );
    Ok(WebRenderPlan {
        requested_backend: request.preferred,
        forced: request.forced,
        backend: caps.backend,
        tier,
        enabled,
        disabled,
        shader_variants,
        msaa_samples,
        shadow_cascades: tier.shadow_cascades(),
        max_lights: tier.max_lights(),
        uniform_palette_joints: uses_palette.then_some(MAX_LOW_JOINTS),
        uniform_binding_limit: caps.limits.max_uniform_buffer_binding_size,
        residency_budget_bytes: tier.residency_budget_bytes(),
    })
}

/// `file:entry` names a Low-tier entry point in [`LOW_SHADERS`].
#[must_use]
pub fn low_entry_exists(variant: &str) -> bool {
    let Some((file, entry)) = variant.split_once(':') else {
        return false;
    };
    LOW_SHADERS
        .iter()
        .any(|s| s.file == file && s.entries.iter().any(|(e, _)| *e == entry))
}

/// Walk [`backend_attempts`] with `probe` (which creates a fresh instance and canvas context for
/// one backend and returns its capabilities, or `None` when no adapter/device was obtained) and
/// select the plan. A WebGPU device too weak for the Standard tier's floor is set aside and the
/// next attempt (WebGL2) is made, as spec 141 § 3 requires.
///
/// # Errors
///
/// `web_no_gpu` when no attempt produced a usable device; otherwise as [`select_web_plan`].
pub fn resolve_web_plan(
    request: WebRenderRequest,
    mut probe: impl FnMut(WebBackend) -> Option<WebCapabilities>,
) -> Result<WebRenderPlan, WebRenderRefusal> {
    let mut tried = Vec::new();
    let mut last_refusal = None;
    for backend in backend_attempts(request) {
        let Some(caps) = probe(backend) else {
            tried.push(format!("{}: no adapter", backend.name()));
            continue;
        };
        if caps.backend == WebBackend::WebGpu && caps.below_floor().is_some() {
            tried.push(format!("{}: below floor", backend.name()));
            continue;
        }
        match select_web_plan(request, &caps) {
            Ok(plan) => return Ok(plan),
            Err(refusal) => {
                tried.push(format!("{}: {}", backend.name(), refusal.code));
                last_refusal = Some(refusal);
            }
        }
    }
    Err(last_refusal.unwrap_or_else(|| WebRenderRefusal {
        code: "web_no_gpu",
        message: format!(
            "this browser offered no usable GPU context ({}); the game needs WebGPU or WebGL2",
            tried.join(", ")
        ),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn low() -> WebRenderPlan {
        select_web_plan(
            WebRenderRequest::forced_webgl2(),
            &WebCapabilities::webgl2_floor(),
        )
        .expect("low plan")
    }

    #[test]
    fn webgl2_floor_selects_low_with_every_storage_and_compute_pass_substituted() {
        let plan = low();
        assert_eq!(plan.tier, WebTier::Low);
        assert_eq!(plan.backend, WebBackend::WebGl2);
        assert_eq!(
            plan.enabled,
            vec![WebPass::ForwardRaster, WebPass::ShadowCascades]
        );
        for pass in WebPass::ALL {
            if matches!(pass, WebPass::ForwardRaster | WebPass::ShadowCascades) {
                continue;
            }
            let d = plan
                .disabled(pass)
                .unwrap_or_else(|| panic!("{} runs on Low", pass.name()));
            assert_eq!(Some(d.fallback), pass.fallback());
        }
        assert_eq!(plan.msaa_samples, 1);
        assert_eq!(plan.uniform_palette_joints, Some(MAX_LOW_JOINTS));
        assert_eq!(plan.uniform_binding_limit, 16 << 10);
        assert_eq!(plan.shadow_cascades, LOW_SHADOW_CASCADES);
        assert!(
            plan.shader_variants
                .contains(&"web_low_post.wgsl:fs_edge_aa".to_string())
        );
        assert!(
            plan.shader_variants
                .contains(&"web_low_forward.wgsl:vs_skinned".to_string())
        );
        assert!(
            plan.shader_variants
                .contains(&"web_low_forward.wgsl:fs_water".to_string())
        );
        assert!(
            plan.shader_variants.iter().all(|v| low_entry_exists(v)),
            "{:?}",
            plan.shader_variants
        );
    }

    #[test]
    fn every_disabled_pass_has_a_gameplay_preserving_substitute() {
        for caps in [
            WebCapabilities::webgl2_floor(),
            WebCapabilities::webgpu_baseline(),
        ] {
            for allow_high in [false, true] {
                let request = WebRenderRequest {
                    preferred: caps.backend,
                    forced: true,
                    allow_high,
                };
                let plan = select_web_plan(request, &caps).expect("plan");
                for pass in WebPass::ALL {
                    assert!(
                        plan.runs(pass) ^ plan.disabled(pass).is_some(),
                        "{} is neither enabled nor disabled exactly once",
                        pass.name()
                    );
                }
                // Simulation-bearing passes keep their simulation on the CPU when disabled.
                for pass in [
                    WebPass::ComputeSkinning,
                    WebPass::GpuMorphTargets,
                    WebPass::GpuParticles,
                    WebPass::GpuCulling,
                ] {
                    if let Some(d) = plan.disabled(pass) {
                        assert!(
                            d.fallback.simulates_on_cpu(),
                            "{} loses its simulation",
                            pass.name()
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn webgpu_baseline_selects_standard_and_high_only_on_opt_in() {
        let caps = WebCapabilities::webgpu_baseline();
        let standard = select_web_plan(WebRenderRequest::default(), &caps).expect("standard");
        assert_eq!(standard.tier, WebTier::Standard);
        assert!(standard.runs(WebPass::GpuCulling));
        assert!(standard.runs(WebPass::ClusteredLights));
        assert!(standard.runs(WebPass::Msaa4));
        assert_eq!(
            standard.disabled(WebPass::GpuParticles).map(|d| d.reason),
            Some("above_tier")
        );
        // Baseline WebGPU has no timestamp feature: the pass is off for a missing requirement.
        let ts = standard.disabled(WebPass::GpuTimestamps).expect("timestamps off");
        assert_eq!(ts.reason, "requirement_missing");
        assert_eq!(ts.missing, vec![PassRequirement::TimestampQuery]);
        let high = select_web_plan(
            WebRenderRequest {
                allow_high: true,
                ..WebRenderRequest::default()
            },
            &caps,
        )
        .expect("high");
        assert_eq!(high.tier, WebTier::High);
        assert!(high.runs(WebPass::GpuParticles));
        assert!(high.runs(WebPass::TemporalReconstruction));
        // No browser tier claims ray tracing or dynamic GI.
        for plan in [&standard, &high] {
            assert_eq!(
                plan.disabled(WebPass::RayTracing).map(|d| d.reason),
                Some("not_on_web")
            );
            assert_eq!(
                plan.disabled(WebPass::DynamicGi).map(|d| d.fallback),
                Some(PassFallback::BakedLightmapsProbes)
            );
        }
    }

    #[test]
    fn forced_downlevel_limits_on_a_webgpu_device_disable_the_same_passes_as_webgl2() {
        let forced = WebCapabilities::webgpu_baseline().clamped_to_webgl2();
        assert_eq!(forced.limits.max_storage_buffers_per_shader_stage, 0);
        assert_eq!(forced.limits.max_uniform_buffer_binding_size, 16 << 10);
        let plan = select_web_plan(WebRenderRequest::forced_webgl2(), &forced).expect("forced");
        assert_eq!(plan.enabled, low().enabled);
        assert_eq!(plan.shader_variants, low().shader_variants);
    }

    #[test]
    fn backend_attempts_retry_webgl2_unless_forced() {
        assert_eq!(
            backend_attempts(WebRenderRequest::default()),
            vec![WebBackend::WebGpu, WebBackend::WebGl2]
        );
        assert_eq!(
            backend_attempts(WebRenderRequest::forced_webgl2()),
            vec![WebBackend::WebGl2]
        );
        // No WebGPU adapter: the fresh WebGL2 attempt is taken and reported as the actual backend.
        let mut calls = Vec::new();
        let plan = resolve_web_plan(WebRenderRequest::default(), |b| {
            calls.push(b);
            (b == WebBackend::WebGl2).then(WebCapabilities::webgl2_floor)
        })
        .expect("fallback");
        assert_eq!(calls, vec![WebBackend::WebGpu, WebBackend::WebGl2]);
        assert_eq!(plan.requested_backend, WebBackend::WebGpu);
        assert_eq!(plan.backend, WebBackend::WebGl2);
        assert_eq!(plan.status().requested_backend, "webgpu");
        assert_eq!(plan.status().backend, "webgl2");
    }

    #[test]
    fn no_gpu_and_sub_floor_devices_are_refused_readably() {
        let err = resolve_web_plan(WebRenderRequest::default(), |_| None).expect_err("no gpu");
        assert_eq!(err.code, "web_no_gpu");
        assert!(err.message.contains("webgpu: no adapter") && err.message.contains("webgl2: no adapter"));
        let mut weak = WebCapabilities::webgl2_floor();
        weak.limits.max_uniform_buffer_binding_size = 4096;
        let err = select_web_plan(WebRenderRequest::forced_webgl2(), &weak).expect_err("weak");
        assert_eq!(err.code, "web_below_webgl2_floor");
        assert!(err.message.contains("max_uniform_buffer_binding_size"));
        let err = select_web_plan(
            WebRenderRequest::forced_webgl2(),
            &WebCapabilities::webgpu_baseline(),
        )
        .expect_err("mismatch");
        assert_eq!(err.code, "web_backend_mismatch");
        // A sub-floor WebGPU device is set aside for the WebGL2 retry, not refused outright.
        let plan = resolve_web_plan(WebRenderRequest::default(), |b| match b {
            WebBackend::WebGpu => {
                let mut c = WebCapabilities::webgpu_baseline();
                c.limits.max_texture_dimension_2d = 1024;
                Some(c)
            }
            WebBackend::WebGl2 => Some(WebCapabilities::webgl2_floor()),
        })
        .expect("retry");
        assert_eq!(plan.backend, WebBackend::WebGl2);
    }

    #[test]
    fn status_serializes_tier_disabled_passes_and_variants() {
        let json = serde_json::to_value(low().status()).expect("json");
        assert_eq!(json["tier"], "low");
        assert_eq!(json["backend"], "webgl2");
        assert_eq!(json["forced_backend"], true);
        let disabled = json["disabled_passes"].as_array().expect("array");
        let culling = disabled
            .iter()
            .find(|d| d["pass"] == "gpu_culling")
            .expect("gpu_culling listed");
        assert_eq!(culling["fallback"], "cpu_culling");
        assert_eq!(culling["reason"], "above_tier");
        assert!(json["shader_variants"].as_array().is_some_and(|v| !v.is_empty()));
    }
}
