// SPDX-License-Identifier: MPL-2.0
//! WebGL2 gate for shaders and draws (spec 141 § 3, ADR-11410).
//!
//! WebGL2 has no compute stage, storage buffers, storage textures, indirect draws, cube-map
//! arrays, binding arrays or immediates, and its uniform bindings are limited to 16 KiB (the
//! device's `max_uniform_buffer_binding_size`). A Low-tier shader must not use any of them, and
//! every entry point must translate to GLSL ES 3.00 with Naga's GLSL backend in WebGL mode,
//! which is what wgpu's WebGL2 backend runs at pipeline creation. [`check_webgl2_module`]
//! reports every violation with the shader, the entry point and a stable kind name, so the web
//! cook can refuse a variant before packaging instead of a browser failing at runtime.
//!
//! [`check_webgl2_draw`] does the same for a draw's pipeline layout and targets against probed
//! [`WebCapabilities`]: storage or oversized uniform bindings, float color targets the device
//! cannot render, MSAA it lacks, vertex strides over the limit and indirect submission.

use naga::back::glsl;
use naga::valid::{Capabilities, ModuleInfo, ValidationFlags, Validator};

use super::plan::{PassRequirement, WebCapabilities};

/// What a violation is. The [`ViolationKind::name`] strings are part of the agent protocol.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ViolationKind {
    /// The WGSL does not parse.
    Parse,
    /// The module fails Naga validation with no optional capabilities.
    Validation,
    /// A compute (or other non-raster) entry point.
    ComputeEntry,
    /// A storage-buffer binding.
    StorageBuffer,
    /// A storage-texture binding.
    StorageTexture,
    /// Workgroup memory.
    WorkgroupMemory,
    /// A binding array (bindless).
    BindingArray,
    /// A cube-map array texture.
    CubeArray,
    /// A ray query or acceleration structure.
    RayQuery,
    /// Immediate data (push constants).
    Immediate,
    /// A uniform binding larger than the device's binding limit.
    UniformTooLarge,
    /// A uniform binding with no declared minimum size (it cannot be checked against the limit).
    UniformSizeUnknown,
    /// A bind group index at or above the device's bind-group limit.
    TooManyBindGroups,
    /// More uniform buffers in one stage than the device allows.
    TooManyUniformBuffers,
    /// More sampled textures in one stage than the device allows.
    TooManySampledTextures,
    /// Naga's GLSL ES 3.00 backend refused the entry point.
    GlslTranslation,
    /// An indirect draw on a device without indirect execution.
    IndirectDraw,
    /// A color target format the device cannot render or blend.
    UnsupportedTarget,
    /// A sample count the device does not support for the target.
    UnsupportedSampleCount,
    /// A vertex buffer stride above the device's limit.
    VertexStrideTooLarge,
    /// More vertex attributes than the device allows.
    TooManyVertexAttributes,
}

impl ViolationKind {
    /// Stable lowercase name (`web_low_shader` reports and cook refusals).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Parse => "parse",
            Self::Validation => "validation",
            Self::ComputeEntry => "compute_entry",
            Self::StorageBuffer => "storage_buffer",
            Self::StorageTexture => "storage_texture",
            Self::WorkgroupMemory => "workgroup_memory",
            Self::BindingArray => "binding_array",
            Self::CubeArray => "cube_array",
            Self::RayQuery => "ray_query",
            Self::Immediate => "immediate",
            Self::UniformTooLarge => "uniform_too_large",
            Self::UniformSizeUnknown => "uniform_size_unknown",
            Self::TooManyBindGroups => "too_many_bind_groups",
            Self::TooManyUniformBuffers => "too_many_uniform_buffers",
            Self::TooManySampledTextures => "too_many_sampled_textures",
            Self::GlslTranslation => "glsl_translation",
            Self::IndirectDraw => "indirect_draw",
            Self::UnsupportedTarget => "unsupported_target",
            Self::UnsupportedSampleCount => "unsupported_sample_count",
            Self::VertexStrideTooLarge => "vertex_stride_too_large",
            Self::TooManyVertexAttributes => "too_many_vertex_attributes",
        }
    }
}

/// One reason a shader or draw cannot run on WebGL2.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebShaderViolation {
    /// The shader file or draw label.
    pub shader: String,
    /// The entry point, when the violation is specific to one.
    pub entry: Option<String>,
    /// What is wrong.
    pub kind: ViolationKind,
    /// Readable detail (binding, sizes, the backend's message).
    pub detail: String,
}

impl std::fmt::Display for WebShaderViolation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.entry {
            Some(entry) => write!(
                f,
                "{}:{entry}: {}: {}",
                self.shader,
                self.kind.name(),
                self.detail
            ),
            None => write!(f, "{}: {}: {}", self.shader, self.kind.name(), self.detail),
        }
    }
}

fn violation(
    shader: &str,
    entry: Option<&str>,
    kind: ViolationKind,
    detail: impl Into<String>,
) -> WebShaderViolation {
    WebShaderViolation {
        shader: shader.to_string(),
        entry: entry.map(str::to_string),
        kind,
        detail: detail.into(),
    }
}

/// Parse, validate and gate a WGSL source for WebGL2 under `limits`.
#[must_use]
pub fn check_webgl2_wgsl(shader: &str, source: &str, limits: &wgpu::Limits) -> Vec<WebShaderViolation> {
    let module = match naga::front::wgsl::parse_str(source) {
        Ok(module) => module,
        Err(err) => {
            return vec![violation(
                shader,
                None,
                ViolationKind::Parse,
                err.emit_to_string(source),
            )];
        }
    };
    check_webgl2_module(shader, &module, limits)
}

/// Gate a parsed module for WebGL2 under `limits`: resource scan per entry point, then GLSL ES
/// 3.00 translation of every raster entry point. An empty result means the module is WebGL2-safe.
#[must_use]
pub fn check_webgl2_module(
    shader: &str,
    module: &naga::Module,
    limits: &wgpu::Limits,
) -> Vec<WebShaderViolation> {
    let mut out = Vec::new();
    // Module-wide type scan: binding arrays and ray queries are refused wherever they appear.
    for (_, ty) in module.types.iter() {
        match ty.inner {
            naga::TypeInner::BindingArray { .. } => out.push(violation(
                shader,
                None,
                ViolationKind::BindingArray,
                format!("type {}", ty.name.as_deref().unwrap_or("<anonymous>")),
            )),
            naga::TypeInner::AccelerationStructure { .. } | naga::TypeInner::RayQuery { .. } => {
                out.push(violation(
                    shader,
                    None,
                    ViolationKind::RayQuery,
                    "acceleration structure or ray query type",
                ));
            }
            _ => {}
        }
    }
    // WebGL2 offers none of the optional validation capabilities.
    let info: ModuleInfo =
        match Validator::new(ValidationFlags::all(), Capabilities::empty()).validate(module) {
            Ok(info) => info,
            Err(err) => {
                out.push(violation(
                    shader,
                    None,
                    ViolationKind::Validation,
                    err.emit_to_string(""),
                ));
                return out;
            }
        };
    for (index, ep) in module.entry_points.iter().enumerate() {
        let entry = Some(ep.name.as_str());
        let raster = matches!(ep.stage, naga::ShaderStage::Vertex | naga::ShaderStage::Fragment);
        if !raster {
            out.push(violation(
                shader,
                entry,
                ViolationKind::ComputeEntry,
                format!("{:?} stage", ep.stage),
            ));
        }
        let uses = info.get_entry_point(index);
        let mut uniform_buffers = 0u32;
        let mut sampled_textures = 0u32;
        for (handle, gv) in module.global_variables.iter() {
            if uses[handle].is_empty() {
                continue;
            }
            let label = gv
                .name
                .clone()
                .unwrap_or_else(|| format!("global {}", handle.index()));
            if let Some(binding) = &gv.binding
                && binding.group >= limits.max_bind_groups
            {
                out.push(violation(
                    shader,
                    entry,
                    ViolationKind::TooManyBindGroups,
                    format!(
                        "{label} at @group({}) (limit {})",
                        binding.group, limits.max_bind_groups
                    ),
                ));
            }
            match gv.space {
                naga::AddressSpace::Storage { .. } => {
                    out.push(violation(shader, entry, ViolationKind::StorageBuffer, label));
                }
                naga::AddressSpace::WorkGroup => {
                    out.push(violation(shader, entry, ViolationKind::WorkgroupMemory, label));
                }
                naga::AddressSpace::Immediate => {
                    out.push(violation(shader, entry, ViolationKind::Immediate, label));
                }
                naga::AddressSpace::Uniform => {
                    uniform_buffers += 1;
                    let bytes = u64::from(module.types[gv.ty].inner.size(module.to_ctx()));
                    if bytes > limits.max_uniform_buffer_binding_size {
                        out.push(violation(
                            shader,
                            entry,
                            ViolationKind::UniformTooLarge,
                            format!(
                                "{label}: {bytes} bytes > {}",
                                limits.max_uniform_buffer_binding_size
                            ),
                        ));
                    }
                }
                naga::AddressSpace::Handle => {
                    if let naga::TypeInner::Image { dim, arrayed, class } = module.types[gv.ty].inner {
                        match class {
                            naga::ImageClass::Storage { .. } => {
                                out.push(violation(
                                    shader,
                                    entry,
                                    ViolationKind::StorageTexture,
                                    label.clone(),
                                ));
                            }
                            _ => sampled_textures += 1,
                        }
                        if dim == naga::ImageDimension::Cube && arrayed {
                            out.push(violation(shader, entry, ViolationKind::CubeArray, label));
                        }
                    }
                }
                _ => {}
            }
        }
        if uniform_buffers > limits.max_uniform_buffers_per_shader_stage {
            out.push(violation(
                shader,
                entry,
                ViolationKind::TooManyUniformBuffers,
                format!(
                    "{uniform_buffers} > {}",
                    limits.max_uniform_buffers_per_shader_stage
                ),
            ));
        }
        if sampled_textures > limits.max_sampled_textures_per_shader_stage {
            out.push(violation(
                shader,
                entry,
                ViolationKind::TooManySampledTextures,
                format!(
                    "{sampled_textures} > {}",
                    limits.max_sampled_textures_per_shader_stage
                ),
            ));
        }
        if raster && let Err(detail) = glsl_es_300(module, &info, &ep.name, ep.stage) {
            out.push(violation(shader, entry, ViolationKind::GlslTranslation, detail));
        }
    }
    out
}

/// Translate one entry point to GLSL ES 3.00 the way wgpu's WebGL2 backend does.
///
/// # Errors
///
/// The backend's message when it refuses the entry point.
pub fn glsl_es_300(
    module: &naga::Module,
    info: &ModuleInfo,
    entry: &str,
    stage: naga::ShaderStage,
) -> Result<String, String> {
    let options = glsl::Options {
        version: glsl::Version::Embedded {
            version: 300,
            is_webgl: true,
        },
        writer_flags: glsl::WriterFlags::ADJUST_COORDINATE_SPACE,
        ..Default::default()
    };
    let pipeline = glsl::PipelineOptions {
        shader_stage: stage,
        entry_point: entry.to_string(),
        multiview: None,
    };
    let mut text = String::new();
    let mut writer = glsl::Writer::new(
        &mut text,
        module,
        info,
        &options,
        &pipeline,
        naga::proc::BoundsCheckPolicies::default(),
    )
    .map_err(|e| e.to_string())?;
    writer.write().map_err(|e| e.to_string())?;
    Ok(text)
}

/// The pipeline-level facts of one draw, for [`check_webgl2_draw`].
#[derive(Clone, Debug, Default)]
pub struct WebDrawDesc {
    /// Draw label for reports.
    pub label: String,
    /// Bind group layouts, by group index.
    pub bind_groups: Vec<Vec<wgpu::BindGroupLayoutEntry>>,
    /// Stride of each vertex buffer, in bytes.
    pub vertex_strides: Vec<u64>,
    /// Vertex attributes across all buffers.
    pub vertex_attributes: u32,
    /// Color target formats.
    pub color_formats: Vec<wgpu::TextureFormat>,
    /// MSAA sample count.
    pub sample_count: u32,
    /// The draw is submitted with `draw_indirect`/`draw_indexed_indirect`.
    pub indirect: bool,
}

/// Gate one draw for the probed device. An empty result means the draw can be issued. Storage
/// bindings, compute visibility and indirect submission are refused only where the device lacks
/// them, so the same check serves the WebGPU tiers; on the WebGL2 floor they are always refused.
#[must_use]
pub fn check_webgl2_draw(draw: &WebDrawDesc, caps: &WebCapabilities) -> Vec<WebShaderViolation> {
    let limits = &caps.limits;
    let name = draw.label.as_str();
    let mut out = Vec::new();
    if draw.bind_groups.len() > limits.max_bind_groups as usize {
        out.push(violation(
            name,
            None,
            ViolationKind::TooManyBindGroups,
            format!("{} > {}", draw.bind_groups.len(), limits.max_bind_groups),
        ));
    }
    // Per-stage counts: [vertex, fragment].
    let mut uniforms = [0u32; 2];
    let mut textures = [0u32; 2];
    for (group, entries) in draw.bind_groups.iter().enumerate() {
        for e in entries {
            let at = format!("@group({group}) @binding({})", e.binding);
            if e.visibility.contains(wgpu::ShaderStages::COMPUTE) && !PassRequirement::Compute.met_by(caps) {
                out.push(violation(
                    name,
                    None,
                    ViolationKind::ComputeEntry,
                    format!("{at} visible to compute"),
                ));
            }
            if e.count.is_some() {
                out.push(violation(name, None, ViolationKind::BindingArray, at.clone()));
            }
            let stages = [
                e.visibility.contains(wgpu::ShaderStages::VERTEX),
                e.visibility.contains(wgpu::ShaderStages::FRAGMENT),
            ];
            match e.ty {
                wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { .. },
                    ..
                } => {
                    let vertex_ok = !stages[0] || PassRequirement::VertexStorage.met_by(caps);
                    if !PassRequirement::StorageBuffers.met_by(caps) || !vertex_ok {
                        out.push(violation(name, None, ViolationKind::StorageBuffer, at));
                    }
                }
                wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    min_binding_size,
                    ..
                } => {
                    for (i, on) in stages.iter().enumerate() {
                        uniforms[i] += u32::from(*on);
                    }
                    match min_binding_size {
                        None => out.push(violation(name, None, ViolationKind::UniformSizeUnknown, at)),
                        Some(size) if size.get() > limits.max_uniform_buffer_binding_size => {
                            out.push(violation(
                                name,
                                None,
                                ViolationKind::UniformTooLarge,
                                format!(
                                    "{at}: {} bytes > {}",
                                    size.get(),
                                    limits.max_uniform_buffer_binding_size
                                ),
                            ))
                        }
                        Some(_) => {}
                    }
                }
                wgpu::BindingType::StorageTexture { .. } => {
                    if !PassRequirement::StorageTextures.met_by(caps) {
                        out.push(violation(name, None, ViolationKind::StorageTexture, at));
                    }
                }
                wgpu::BindingType::Texture { view_dimension, .. } => {
                    for (i, on) in stages.iter().enumerate() {
                        textures[i] += u32::from(*on);
                    }
                    if view_dimension == wgpu::TextureViewDimension::CubeArray
                        && !caps.downlevel.contains(wgpu::DownlevelFlags::CUBE_ARRAY_TEXTURES)
                    {
                        out.push(violation(name, None, ViolationKind::CubeArray, at));
                    }
                }
                wgpu::BindingType::AccelerationStructure { .. } => {
                    out.push(violation(name, None, ViolationKind::RayQuery, at));
                }
                _ => {}
            }
        }
    }
    for (i, stage) in ["vertex", "fragment"].iter().enumerate() {
        if uniforms[i] > limits.max_uniform_buffers_per_shader_stage {
            out.push(violation(
                name,
                Some(stage),
                ViolationKind::TooManyUniformBuffers,
                format!(
                    "{} > {}",
                    uniforms[i], limits.max_uniform_buffers_per_shader_stage
                ),
            ));
        }
        if textures[i] > limits.max_sampled_textures_per_shader_stage {
            out.push(violation(
                name,
                Some(stage),
                ViolationKind::TooManySampledTextures,
                format!(
                    "{} > {}",
                    textures[i], limits.max_sampled_textures_per_shader_stage
                ),
            ));
        }
    }
    for (slot, stride) in draw.vertex_strides.iter().enumerate() {
        if *stride > u64::from(limits.max_vertex_buffer_array_stride) {
            out.push(violation(
                name,
                None,
                ViolationKind::VertexStrideTooLarge,
                format!(
                    "buffer {slot}: {stride} > {}",
                    limits.max_vertex_buffer_array_stride
                ),
            ));
        }
    }
    if draw.vertex_attributes > limits.max_vertex_attributes {
        out.push(violation(
            name,
            None,
            ViolationKind::TooManyVertexAttributes,
            format!("{} > {}", draw.vertex_attributes, limits.max_vertex_attributes),
        ));
    }
    for format in &draw.color_formats {
        let float_target = matches!(
            format,
            wgpu::TextureFormat::Rgba16Float
                | wgpu::TextureFormat::Rg16Float
                | wgpu::TextureFormat::R16Float
                | wgpu::TextureFormat::Rgba32Float
                | wgpu::TextureFormat::Rg32Float
                | wgpu::TextureFormat::R32Float
                | wgpu::TextureFormat::Rg11b10Ufloat
        );
        if float_target && !caps.hdr_render_target {
            out.push(violation(
                name,
                None,
                ViolationKind::UnsupportedTarget,
                format!("{format:?}"),
            ));
        }
    }
    if (draw.sample_count == 4 && !caps.msaa4) || !matches!(draw.sample_count, 1 | 4) {
        out.push(violation(
            name,
            None,
            ViolationKind::UnsupportedSampleCount,
            format!("{} samples", draw.sample_count),
        ));
    }
    if draw.indirect && !caps.downlevel.contains(wgpu::DownlevelFlags::INDIRECT_EXECUTION) {
        out.push(violation(
            name,
            None,
            ViolationKind::IndirectDraw,
            "indirect submission",
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::num::NonZeroU64;

    use super::*;
    use crate::web_game::{LOW_SHADERS, WebRenderRequest, select_web_plan};

    /// `web_low_has_no_forbidden_resources` (CPU half): every Low-tier shader passes the gate
    /// under forced WebGL2 downlevel limits, entry point by entry point, and the entry list in
    /// [`LOW_SHADERS`] is exactly the module's entry points. The real-WebGL2 half runs in the
    /// browser acceptance package.
    #[test]
    fn web_low_has_no_forbidden_resources() {
        let limits = wgpu::Limits::downlevel_webgl2_defaults();
        for shader in LOW_SHADERS {
            let found = check_webgl2_wgsl(shader.file, shader.source, &limits);
            assert!(
                found.is_empty(),
                "{}",
                found
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("\n")
            );
            let module = naga::front::wgsl::parse_str(shader.source).expect("parses");
            let mut listed: Vec<(&str, naga::ShaderStage)> = shader.entries.to_vec();
            let mut actual: Vec<(&str, naga::ShaderStage)> = module
                .entry_points
                .iter()
                .map(|e| (e.name.as_str(), e.stage))
                .collect();
            listed.sort_by_key(|(n, _)| *n);
            actual.sort_by_key(|(n, _)| *n);
            assert_eq!(listed, actual, "{}: LOW_SHADERS entry list is stale", shader.file);
            // Every entry really becomes GLSL ES 3.00 with uniform blocks and samplers only.
            let info = Validator::new(ValidationFlags::all(), Capabilities::empty())
                .validate(&module)
                .expect("validates");
            for (entry, stage) in shader.entries {
                let src = glsl_es_300(&module, &info, entry, *stage).expect("translates");
                assert!(src.starts_with("#version 300 es"), "{entry}");
                assert!(!src.contains(" buffer "), "{entry} declares a storage buffer");
                assert!(!src.contains("image2D"), "{entry} declares a storage image");
            }
        }
    }

    #[test]
    fn every_low_plan_variant_is_a_gated_low_entry() {
        let plan = select_web_plan(
            WebRenderRequest::forced_webgl2(),
            &WebCapabilities::webgl2_floor(),
        )
        .expect("plan");
        let gated: HashSet<String> = LOW_SHADERS
            .iter()
            .flat_map(|s| s.entries.iter().map(move |(e, _)| format!("{}:{e}", s.file)))
            .collect();
        for variant in &plan.shader_variants {
            assert!(gated.contains(variant), "{variant} is drawn on Low but not gated");
        }
    }

    #[test]
    fn the_gate_refuses_each_forbidden_resource_by_kind() {
        let limits = wgpu::Limits::downlevel_webgl2_defaults();
        let cases: [(&str, &str, ViolationKind); 6] = [
            (
                "storage",
                "@group(0) @binding(0) var<storage, read> d: array<vec4<f32>>;
                 @vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> { return d[i]; }",
                ViolationKind::StorageBuffer,
            ),
            (
                "compute",
                "@compute @workgroup_size(1) fn cs() {}",
                ViolationKind::ComputeEntry,
            ),
            (
                "storage_texture",
                "@group(0) @binding(0) var t: texture_storage_2d<rgba8unorm, write>;
                 @fragment fn fs(@builtin(position) p: vec4<f32>) -> @location(0) vec4<f32> {
                     textureStore(t, vec2<i32>(p.xy), vec4<f32>(1.0)); return vec4<f32>(0.0); }",
                ViolationKind::StorageTexture,
            ),
            (
                "big_uniform",
                "struct Big { m: array<vec4<f32>, 1025> }
                 @group(0) @binding(0) var<uniform> u: Big;
                 @vertex fn vs() -> @builtin(position) vec4<f32> { return u.m[0]; }",
                ViolationKind::UniformTooLarge,
            ),
            (
                "group4",
                "@group(4) @binding(0) var<uniform> u: vec4<f32>;
                 @vertex fn vs() -> @builtin(position) vec4<f32> { return u; }",
                ViolationKind::TooManyBindGroups,
            ),
            (
                "workgroup",
                "var<workgroup> w: array<u32, 64>;
                 @compute @workgroup_size(64) fn cs(@builtin(local_invocation_index) i: u32) { w[i] = i; }",
                ViolationKind::WorkgroupMemory,
            ),
        ];
        for (name, src, kind) in cases {
            let found = check_webgl2_wgsl(name, src, &limits);
            assert!(found.iter().any(|v| v.kind == kind), "{name}: {found:?}");
        }
        // 1024 vec4 = exactly 16 KiB is allowed; one more is refused (the case above).
        let at_limit = "struct Fits { m: array<vec4<f32>, 1024> }
             @group(0) @binding(0) var<uniform> u: Fits;
             @vertex fn vs() -> @builtin(position) vec4<f32> { return u.m[0]; }";
        assert!(check_webgl2_wgsl("fits", at_limit, &limits).is_empty());
    }

    /// The gate is not vacuous on real engine shaders: the desktop compute passes (clustered
    /// light build, which the Low tier replaces with bounded uniform lights) are refused.
    #[test]
    fn desktop_compute_shaders_are_refused_on_webgl2() {
        let limits = wgpu::Limits::downlevel_webgl2_defaults();
        let mut refused = 0usize;
        for (name, source, defs) in crate::shader_check::shader_sources() {
            if name != "cluster_build.wgsl" {
                continue;
            }
            let module = crate::shader_lib::compose_source(source, name, defs).expect("composes");
            let found = check_webgl2_module(name, &module, &limits);
            assert!(!found.is_empty(), "{name} passed the WebGL2 gate");
            refused += 1;
        }
        assert_eq!(
            refused, 1,
            "cluster_build.wgsl is no longer in the engine shader set"
        );
    }

    fn uniform(binding: u32, bytes: u64) -> wgpu::BindGroupLayoutEntry {
        wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: NonZeroU64::new(bytes),
            },
            count: None,
        }
    }

    #[test]
    fn low_draws_are_checked_against_probed_limits() {
        let caps = WebCapabilities::webgl2_floor();
        let good = WebDrawDesc {
            label: "low_static".into(),
            bind_groups: vec![vec![uniform(0, 4096)], vec![uniform(0, 256)]],
            vertex_strides: vec![32, 80],
            vertex_attributes: 9,
            color_formats: vec![wgpu::TextureFormat::Rgba8UnormSrgb],
            sample_count: 1,
            indirect: false,
        };
        assert!(check_webgl2_draw(&good, &caps).is_empty());
        let bad = WebDrawDesc {
            label: "desktop".into(),
            bind_groups: vec![vec![
                uniform(0, 32 << 10),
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
            ]],
            vertex_strides: vec![256],
            vertex_attributes: 17,
            color_formats: vec![wgpu::TextureFormat::Rgba16Float],
            sample_count: 4,
            indirect: true,
        };
        let kinds: HashSet<ViolationKind> = check_webgl2_draw(&bad, &caps).iter().map(|v| v.kind).collect();
        for kind in [
            ViolationKind::UniformTooLarge,
            ViolationKind::StorageBuffer,
            ViolationKind::VertexStrideTooLarge,
            ViolationKind::TooManyVertexAttributes,
            ViolationKind::UnsupportedTarget,
            ViolationKind::UnsupportedSampleCount,
            ViolationKind::IndirectDraw,
        ] {
            assert!(kinds.contains(&kind), "{} not reported: {kinds:?}", kind.name());
        }
        // On a WebGPU baseline device the same draw (attributes trimmed to its limit) is valid.
        let webgpu = WebCapabilities::webgpu_baseline();
        let mut ok = bad.clone();
        ok.vertex_attributes = 16;
        assert!(
            check_webgl2_draw(&ok, &webgpu).is_empty(),
            "{:?}",
            check_webgl2_draw(&ok, &webgpu)
        );
    }
}
