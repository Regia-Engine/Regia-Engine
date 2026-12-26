// SPDX-License-Identifier: MPL-2.0
//! The browser Low tier's pipeline set (spec 141 § 3, ADR-11410).
//!
//! One definition of every Low pipeline (entry points, bind group layouts, vertex buffers,
//! blending, depth state) that both the browser host and the GL-backend test create, so the
//! layouts the gate checks are the layouts that are drawn with:
//!
//! - [`LowPipelineKind`] names the eleven pipelines; [`LowPipelineKind::draw_desc`] is the draw
//!   the WebGL2 gate ([`super::check_webgl2_draw`]) checks and [`LowPipelineKind::for_draw`] maps
//!   a CPU draw list entry ([`super::LowDrawClass`]) to the pipeline that draws it.
//! - [`low_bind_group_entries`] are the five bind group layouts, sized from the host uniform
//!   blocks of [`super::uniforms`] (themselves checked against the WGSL by the shader-contract
//!   ratchet).
//! - [`LowPipelines::new`] gates every pipeline against the probed capabilities **before**
//!   creating anything, then creates the layouts, both shader modules and all eleven pipelines.
//!   wgpu reports driver-side rejections asynchronously, so a caller that wants them wraps the
//!   call in a validation error scope (the GL test does).

use std::num::NonZeroU64;

use super::uniforms::{
    LowFrameUniform, LowMaterialUniform, LowPostUniform, LowShadowPassUniform, LowSkinUniform,
};
use super::{
    LowDrawClass, WEB_LOW_FORWARD_WGSL, WEB_LOW_POST_WGSL, WebCapabilities, WebDrawDesc, WebShaderViolation,
    check_webgl2_draw,
};

/// Index of the frame layout (forward group 0: frame uniform, shadow atlas, comparison sampler).
pub const LOW_LAYOUT_FRAME: usize = 0;
/// Index of the material layout (forward group 1: material uniform, four maps, lightmap).
pub const LOW_LAYOUT_MATERIAL: usize = 1;
/// Index of the skin palette layout (forward group 2).
pub const LOW_LAYOUT_SKIN: usize = 2;
/// Index of the shadow pass layout (forward group 3).
pub const LOW_LAYOUT_SHADOW_PASS: usize = 3;
/// Index of the post layout (post group 0: post uniform, source image, sampler).
pub const LOW_LAYOUT_POST: usize = 4;

/// Bytes per mesh vertex: position, normal, tangent, uv0, uv1.
pub const LOW_VERTEX_STRIDE: u64 = 56;
/// Bytes per instance: the three rows of a 3×4 affine model matrix, then the lightmap scale and
/// offset (`model_row0..2`, `lightmap_rect` in the shader).
pub const LOW_INSTANCE_STRIDE: u64 = 64;
/// Bytes per skin vertex: four joint slots (u32) and four weights (f32).
pub const LOW_SKIN_STRIDE: u64 = 32;

const VERTEX_ATTRIBUTES: [wgpu::VertexAttribute; 5] = [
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
    wgpu::VertexAttribute {
        format: wgpu::VertexFormat::Float32x4,
        offset: 24,
        shader_location: 2,
    },
    wgpu::VertexAttribute {
        format: wgpu::VertexFormat::Float32x2,
        offset: 40,
        shader_location: 3,
    },
    wgpu::VertexAttribute {
        format: wgpu::VertexFormat::Float32x2,
        offset: 48,
        shader_location: 4,
    },
];

const INSTANCE_ATTRIBUTES: [wgpu::VertexAttribute; 4] = [
    wgpu::VertexAttribute {
        format: wgpu::VertexFormat::Float32x4,
        offset: 0,
        shader_location: 5,
    },
    wgpu::VertexAttribute {
        format: wgpu::VertexFormat::Float32x4,
        offset: 16,
        shader_location: 6,
    },
    wgpu::VertexAttribute {
        format: wgpu::VertexFormat::Float32x4,
        offset: 32,
        shader_location: 7,
    },
    wgpu::VertexAttribute {
        format: wgpu::VertexFormat::Float32x4,
        offset: 48,
        shader_location: 8,
    },
];

const SKIN_ATTRIBUTES: [wgpu::VertexAttribute; 2] = [
    wgpu::VertexAttribute {
        format: wgpu::VertexFormat::Uint32x4,
        offset: 0,
        shader_location: 9,
    },
    wgpu::VertexAttribute {
        format: wgpu::VertexFormat::Float32x4,
        offset: 16,
        shader_location: 10,
    },
];

fn uniform(binding: u32, bytes: usize, visibility: wgpu::ShaderStages) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: NonZeroU64::new(bytes as u64),
        },
        count: None,
    }
}

fn texture(binding: u32, sample_type: wgpu::TextureSampleType) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type,
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    }
}

fn sampler(binding: u32, kind: wgpu::SamplerBindingType) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Sampler(kind),
        count: None,
    }
}

/// The five Low-tier bind group layouts, indexed by the `LOW_LAYOUT_*` constants, exactly as
/// `web_low_forward.wgsl` and `web_low_post.wgsl` declare them.
#[must_use]
pub fn low_bind_group_entries() -> [Vec<wgpu::BindGroupLayoutEntry>; 5] {
    let float = wgpu::TextureSampleType::Float { filterable: true };
    let filtering = wgpu::SamplerBindingType::Filtering;
    [
        vec![
            uniform(
                0,
                size_of::<LowFrameUniform>(),
                wgpu::ShaderStages::VERTEX_FRAGMENT,
            ),
            texture(1, wgpu::TextureSampleType::Depth),
            sampler(2, wgpu::SamplerBindingType::Comparison),
        ],
        vec![
            uniform(0, size_of::<LowMaterialUniform>(), wgpu::ShaderStages::FRAGMENT),
            texture(1, float),
            texture(2, float),
            texture(3, float),
            texture(4, float),
            sampler(5, filtering),
            texture(6, float),
            sampler(7, filtering),
        ],
        vec![uniform(
            0,
            size_of::<LowSkinUniform>(),
            wgpu::ShaderStages::VERTEX,
        )],
        vec![uniform(
            0,
            size_of::<LowShadowPassUniform>(),
            wgpu::ShaderStages::VERTEX,
        )],
        vec![
            uniform(0, size_of::<LowPostUniform>(), wgpu::ShaderStages::FRAGMENT),
            texture(1, float),
            sampler(2, filtering),
        ],
    ]
}

/// The eleven pipelines of the Low tier.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LowPipelineKind {
    /// Static mesh, opaque.
    Opaque,
    /// Static mesh, alpha-tested.
    Masked,
    /// Static mesh, premultiplied-alpha blend, no depth write (drawn back to front).
    Transparent,
    /// Static mesh, forward water material, premultiplied-alpha blend, no depth write.
    Water,
    /// Uniform-palette skinned mesh, opaque.
    SkinnedOpaque,
    /// Depth-only cascade render into the shadow atlas.
    Shadow,
    /// Fullscreen edge anti-aliasing.
    EdgeAa,
    /// Fullscreen copy.
    Copy,
    /// Depth-only cascade render of an alpha-tested caster: discards below the material's
    /// cutoff, so a cut-out card casts only its opaque texels.
    ShadowMasked,
    /// Depth-only cascade render of a uniform-palette skinned opaque caster: the same palette
    /// blend as [`Self::SkinnedOpaque`], so the shadow follows the forward pose.
    ShadowSkinned,
    /// Depth-only cascade render of a uniform-palette skinned alpha-tested caster: blends the
    /// same palette as [`Self::SkinnedOpaque`] and discards below the material's cutoff, so an
    /// animated cut-out caster projects only its kept texels at its skinned pose.
    ShadowSkinnedMasked,
}

impl LowPipelineKind {
    /// Every pipeline, in the order [`LowPipelines`] stores them.
    pub const ALL: [Self; 11] = [
        Self::Opaque,
        Self::Masked,
        Self::Transparent,
        Self::Water,
        Self::SkinnedOpaque,
        Self::Shadow,
        Self::EdgeAa,
        Self::Copy,
        Self::ShadowMasked,
        Self::ShadowSkinned,
        Self::ShadowSkinnedMasked,
    ];

    fn index(self) -> usize {
        self as usize
    }

    /// `(vertex entry, fragment entry)`.
    #[must_use]
    pub fn entries(self) -> (&'static str, &'static str) {
        match self {
            Self::Opaque => ("vs_static", "fs_opaque"),
            Self::Masked => ("vs_static", "fs_masked"),
            Self::Transparent => ("vs_static", "fs_transparent"),
            Self::Water => ("vs_static", "fs_water"),
            Self::SkinnedOpaque => ("vs_skinned", "fs_opaque"),
            Self::Shadow => ("vs_shadow", "fs_shadow"),
            Self::EdgeAa => ("vs_fullscreen", "fs_edge_aa"),
            Self::Copy => ("vs_fullscreen", "fs_copy"),
            Self::ShadowMasked => ("vs_shadow_masked", "fs_shadow_masked"),
            Self::ShadowSkinned => ("vs_shadow_skinned", "fs_shadow"),
            Self::ShadowSkinnedMasked => ("vs_shadow_skinned_masked", "fs_shadow_masked"),
        }
    }

    /// Stable `vertex+fragment` label.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Opaque => "vs_static+fs_opaque",
            Self::Masked => "vs_static+fs_masked",
            Self::Transparent => "vs_static+fs_transparent",
            Self::Water => "vs_static+fs_water",
            Self::SkinnedOpaque => "vs_skinned+fs_opaque",
            Self::Shadow => "vs_shadow+fs_shadow",
            Self::EdgeAa => "vs_fullscreen+fs_edge_aa",
            Self::Copy => "vs_fullscreen+fs_copy",
            Self::ShadowMasked => "vs_shadow_masked+fs_shadow_masked",
            Self::ShadowSkinned => "vs_shadow_skinned+fs_shadow",
            Self::ShadowSkinnedMasked => "vs_shadow_skinned_masked+fs_shadow_masked",
        }
    }

    /// The shader file this pipeline's entries live in.
    #[must_use]
    pub fn shader_file(self) -> &'static str {
        if self.is_post() {
            "web_low_post.wgsl"
        } else {
            "web_low_forward.wgsl"
        }
    }

    /// Fullscreen post pipeline (no vertex buffers, no depth).
    #[must_use]
    pub fn is_post(self) -> bool {
        matches!(self, Self::EdgeAa | Self::Copy)
    }

    /// Reads the skin palette (group 2) and the skin vertex buffer (slot 2).
    #[must_use]
    pub fn is_skinned(self) -> bool {
        matches!(
            self,
            Self::SkinnedOpaque | Self::ShadowSkinned | Self::ShadowSkinnedMasked
        )
    }

    /// Writes depth only (no color target).
    #[must_use]
    pub fn is_depth_only(self) -> bool {
        matches!(
            self,
            Self::Shadow | Self::ShadowMasked | Self::ShadowSkinned | Self::ShadowSkinnedMasked
        )
    }

    /// Color blending; `None` = replace (and depth writes on).
    #[must_use]
    pub fn blend(self) -> Option<wgpu::BlendState> {
        match self {
            Self::Transparent | Self::Water => Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
            _ => None,
        }
    }

    /// The layout bound at each shader group slot (`None` = an empty slot the pipeline does not
    /// read; the shadow pipelines leave group 0 empty so the atlas they render is not bound,
    /// masked shadow pipelines bind the caster's material at group 1 for its cutoff and skinned
    /// shadow pipelines bind the caster's palette at group 2).
    #[must_use]
    pub fn group_layouts(self) -> &'static [Option<usize>] {
        match self {
            Self::Opaque | Self::Masked | Self::Transparent | Self::Water => {
                &[Some(LOW_LAYOUT_FRAME), Some(LOW_LAYOUT_MATERIAL)]
            }
            Self::SkinnedOpaque => &[
                Some(LOW_LAYOUT_FRAME),
                Some(LOW_LAYOUT_MATERIAL),
                Some(LOW_LAYOUT_SKIN),
            ],
            Self::Shadow => &[None, None, None, Some(LOW_LAYOUT_SHADOW_PASS)],
            Self::ShadowMasked => &[
                None,
                Some(LOW_LAYOUT_MATERIAL),
                None,
                Some(LOW_LAYOUT_SHADOW_PASS),
            ],
            Self::ShadowSkinned => &[None, None, Some(LOW_LAYOUT_SKIN), Some(LOW_LAYOUT_SHADOW_PASS)],
            Self::ShadowSkinnedMasked => &[
                None,
                Some(LOW_LAYOUT_MATERIAL),
                Some(LOW_LAYOUT_SKIN),
                Some(LOW_LAYOUT_SHADOW_PASS),
            ],
            Self::EdgeAa | Self::Copy => &[Some(LOW_LAYOUT_POST)],
        }
    }

    /// Vertex buffers by slot: mesh vertices, instances, then skin vertices for the skinned
    /// pipelines; none for post.
    #[must_use]
    pub fn vertex_buffers(self) -> Vec<wgpu::VertexBufferLayout<'static>> {
        if self.is_post() {
            return Vec::new();
        }
        let mut buffers = vec![
            wgpu::VertexBufferLayout {
                array_stride: LOW_VERTEX_STRIDE,
                step_mode: wgpu::VertexStepMode::Vertex,
                attributes: &VERTEX_ATTRIBUTES,
            },
            wgpu::VertexBufferLayout {
                array_stride: LOW_INSTANCE_STRIDE,
                step_mode: wgpu::VertexStepMode::Instance,
                attributes: &INSTANCE_ATTRIBUTES,
            },
        ];
        if self.is_skinned() {
            buffers.push(wgpu::VertexBufferLayout {
                array_stride: LOW_SKIN_STRIDE,
                step_mode: wgpu::VertexStepMode::Vertex,
                attributes: &SKIN_ATTRIBUTES,
            });
        }
        buffers
    }

    /// The draw the WebGL2 gate checks for this pipeline with `color` as its target format.
    #[must_use]
    pub fn draw_desc(self, color: wgpu::TextureFormat) -> WebDrawDesc {
        let entries = low_bind_group_entries();
        let buffers = self.vertex_buffers();
        WebDrawDesc {
            label: self.label().to_owned(),
            bind_groups: self
                .group_layouts()
                .iter()
                .map(|slot| slot.map_or_else(Vec::new, |layout| entries[layout].clone()))
                .collect(),
            vertex_strides: buffers.iter().map(|b| b.array_stride).collect(),
            vertex_attributes: buffers
                .iter()
                .map(|b| u32::try_from(b.attributes.len()).unwrap_or(u32::MAX))
                .sum(),
            color_formats: if self.is_depth_only() {
                Vec::new()
            } else {
                vec![color]
            },
            sample_count: 1,
            indirect: false,
        }
    }

    /// The shadow pipeline of a caster of `class` that does (`palette`) or does not carry a skin
    /// palette: [`Self::Shadow`] for opaque, [`Self::ShadowSkinned`] for palette-skinned opaque,
    /// [`Self::ShadowMasked`] for static/CPU-skinned alpha-tested casters and
    /// [`Self::ShadowSkinnedMasked`] for palette-skinned alpha-tested casters. `None` for a class
    /// that never casts (transparent, water).
    #[must_use]
    pub fn shadow_for(class: LowDrawClass, palette: bool) -> Option<Self> {
        match (class, palette) {
            (LowDrawClass::Opaque, false) => Some(Self::Shadow),
            (LowDrawClass::Opaque, true) => Some(Self::ShadowSkinned),
            (LowDrawClass::Masked, false) => Some(Self::ShadowMasked),
            (LowDrawClass::Masked, true) => Some(Self::ShadowSkinnedMasked),
            _ => None,
        }
    }

    /// The pipeline that draws a CPU draw-list entry, and whether the mesh must be skinned on
    /// the CPU first ([`super::cpu_skin_positions`]): only opaque skinned meshes have a palette
    /// pipeline, so a skinned alpha-tested, transparent or water mesh is CPU-skinned and drawn
    /// with the static pipeline of its class.
    #[must_use]
    pub fn for_draw(class: LowDrawClass, skinned: bool) -> (Self, bool) {
        match (class, skinned) {
            (LowDrawClass::Opaque, false) => (Self::Opaque, false),
            (LowDrawClass::Opaque, true) => (Self::SkinnedOpaque, false),
            (LowDrawClass::Masked, s) => (Self::Masked, s),
            (LowDrawClass::Transparent, s) => (Self::Transparent, s),
            (LowDrawClass::Water, s) => (Self::Water, s),
        }
    }
}

/// A Low pipeline failed the WebGL2 draw gate for the probed device. `code` is part of the agent
/// protocol: `web_low_pipeline_refused`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LowPipelineError {
    /// `web_low_pipeline_refused`.
    pub code: &'static str,
    /// The pipeline's `vertex+fragment` label.
    pub pipeline: &'static str,
    /// What the gate refused.
    pub violations: Vec<WebShaderViolation>,
}

impl std::fmt::Display for LowPipelineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}: ", self.code, self.pipeline)?;
        for (i, violation) in self.violations.iter().enumerate() {
            if i > 0 {
                f.write_str("; ")?;
            }
            write!(f, "{violation}")?;
        }
        Ok(())
    }
}

impl std::error::Error for LowPipelineError {}

/// Gate every Low pipeline against `caps` without creating anything. An empty result means
/// [`LowPipelines::new`] will not refuse.
#[must_use]
pub fn gate_low_pipelines(caps: &WebCapabilities, color: wgpu::TextureFormat) -> Vec<LowPipelineError> {
    LowPipelineKind::ALL
        .iter()
        .filter_map(|&kind| {
            let violations = check_webgl2_draw(&kind.draw_desc(color), caps);
            (!violations.is_empty()).then(|| LowPipelineError {
                code: "web_low_pipeline_refused",
                pipeline: kind.label(),
                violations,
            })
        })
        .collect()
}

/// The created Low pipeline set: five bind group layouts and eleven pipelines.
#[derive(Debug)]
pub struct LowPipelines {
    layouts: [wgpu::BindGroupLayout; 5],
    pipelines: Vec<wgpu::RenderPipeline>,
    color: wgpu::TextureFormat,
    depth: wgpu::TextureFormat,
}

impl LowPipelines {
    /// Gate, then create every layout and pipeline for `color` / `depth` targets. Refuses (and
    /// creates nothing) when any pipeline fails the WebGL2 draw gate for `caps`.
    ///
    /// # Errors
    ///
    /// The first pipeline the gate refuses, with every violation.
    pub fn new(
        device: &wgpu::Device,
        caps: &WebCapabilities,
        color: wgpu::TextureFormat,
        depth: wgpu::TextureFormat,
    ) -> Result<Self, LowPipelineError> {
        let _span = tracing::debug_span!("web_low_pipelines").entered();
        if let Some(refusal) = gate_low_pipelines(caps, color).into_iter().next() {
            return Err(refusal);
        }
        let layouts = low_bind_group_entries().map(|entries| {
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("web low"),
                entries: &entries,
            })
        });
        let module = |file: &'static str, source: &'static str| {
            device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some(file),
                source: wgpu::ShaderSource::Wgsl(source.into()),
            })
        };
        let forward = module("web_low_forward.wgsl", WEB_LOW_FORWARD_WGSL);
        let post = module("web_low_post.wgsl", WEB_LOW_POST_WGSL);
        let mut pipelines = Vec::with_capacity(LowPipelineKind::ALL.len());
        for kind in LowPipelineKind::ALL {
            let module = if kind.is_post() { &post } else { &forward };
            let groups: Vec<Option<&wgpu::BindGroupLayout>> = kind
                .group_layouts()
                .iter()
                .map(|slot| slot.map(|i| &layouts[i]))
                .collect();
            let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some(kind.label()),
                bind_group_layouts: &groups,
                immediate_size: 0,
            });
            let buffers: Vec<Option<wgpu::VertexBufferLayout<'static>>> =
                kind.vertex_buffers().into_iter().map(Some).collect();
            let targets = [Some(wgpu::ColorTargetState {
                format: color,
                blend: kind.blend(),
                write_mask: wgpu::ColorWrites::ALL,
            })];
            let color_targets: &[Option<wgpu::ColorTargetState>] =
                if kind.is_depth_only() { &[] } else { &targets };
            let depth_stencil = (!kind.is_post()).then(|| wgpu::DepthStencilState {
                format: depth,
                depth_write_enabled: Some(kind.blend().is_none()),
                depth_compare: Some(wgpu::CompareFunction::LessEqual),
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            });
            let (vs, fs) = kind.entries();
            pipelines.push(device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(kind.label()),
                layout: Some(&layout),
                vertex: wgpu::VertexState {
                    module,
                    entry_point: Some(vs),
                    buffers: &buffers,
                    compilation_options: Default::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module,
                    entry_point: Some(fs),
                    targets: color_targets,
                    compilation_options: Default::default(),
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil,
                multisample: wgpu::MultisampleState::default(),
                multiview_mask: None,
                cache: None,
            }));
        }
        Ok(Self {
            layouts,
            pipelines,
            color,
            depth,
        })
    }

    /// The color target format every color pipeline was created for.
    #[must_use]
    pub fn color_format(&self) -> wgpu::TextureFormat {
        self.color
    }

    /// The depth format of the forward pipelines and of the shadow atlas.
    #[must_use]
    pub fn depth_format(&self) -> wgpu::TextureFormat {
        self.depth
    }

    /// The bind group layout at a `LOW_LAYOUT_*` index (clamped to the post layout).
    #[must_use]
    pub fn layout(&self, index: usize) -> &wgpu::BindGroupLayout {
        &self.layouts[index.min(LOW_LAYOUT_POST)]
    }

    /// The pipeline of `kind`.
    #[must_use]
    pub fn pipeline(&self, kind: LowPipelineKind) -> Option<&wgpu::RenderPipeline> {
        self.pipelines.get(kind.index())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web_game::{ViolationKind, low_entry_exists};

    #[test]
    fn every_low_pipeline_passes_the_webgl2_floor_and_names_real_entries() {
        let caps = WebCapabilities::webgl2_floor();
        let refused = gate_low_pipelines(&caps, wgpu::TextureFormat::Rgba8Unorm);
        assert!(refused.is_empty(), "{refused:?}");
        for kind in LowPipelineKind::ALL {
            let (vs, fs) = kind.entries();
            assert_eq!(kind.label(), format!("{vs}+{fs}"));
            for entry in [vs, fs] {
                assert!(
                    low_entry_exists(&format!("{}:{entry}", kind.shader_file())),
                    "{kind:?}: {entry} is not a gated Low entry"
                );
            }
            assert_eq!(LowPipelineKind::ALL[kind.index()], kind);
        }
    }

    #[test]
    fn layouts_follow_the_shader_groups_and_the_host_uniform_sizes() {
        let entries = low_bind_group_entries();
        let size = |layout: usize| match entries[layout][0].ty {
            wgpu::BindingType::Buffer { min_binding_size, .. } => min_binding_size.map_or(0, NonZeroU64::get),
            _ => 0,
        };
        assert_eq!(
            [0, 1, 2, 3, 4].map(size),
            [1200, 80, 3072, 64, 32],
            "the Low uniform blocks' sizes moved: update the WGSL, uniforms.rs and this layout together"
        );
        let shadow = LowPipelineKind::Shadow.draw_desc(wgpu::TextureFormat::Rgba8Unorm);
        assert_eq!(shadow.bind_groups.len(), 4);
        assert!(shadow.bind_groups[..3].iter().all(Vec::is_empty));
        assert!(shadow.color_formats.is_empty());
        let masked = LowPipelineKind::ShadowMasked.draw_desc(wgpu::TextureFormat::Rgba8Unorm);
        assert_eq!(masked.bind_groups.len(), 4);
        assert!(masked.bind_groups[0].is_empty() && masked.bind_groups[2].is_empty());
        assert_eq!(masked.bind_groups[1], entries[LOW_LAYOUT_MATERIAL]);
        assert!(masked.color_formats.is_empty());
        let skinned_shadow = LowPipelineKind::ShadowSkinned.draw_desc(wgpu::TextureFormat::Rgba8Unorm);
        assert_eq!(skinned_shadow.bind_groups.len(), 4);
        assert!(skinned_shadow.bind_groups[0].is_empty() && skinned_shadow.bind_groups[1].is_empty());
        assert_eq!(skinned_shadow.bind_groups[2], entries[LOW_LAYOUT_SKIN]);
        assert_eq!(skinned_shadow.bind_groups[3], entries[LOW_LAYOUT_SHADOW_PASS]);
        assert_eq!(skinned_shadow.vertex_strides, vec![56, 64, 32]);
        assert!(skinned_shadow.color_formats.is_empty());
        let skinned_masked_shadow =
            LowPipelineKind::ShadowSkinnedMasked.draw_desc(wgpu::TextureFormat::Rgba8Unorm);
        assert_eq!(skinned_masked_shadow.bind_groups.len(), 4);
        assert!(skinned_masked_shadow.bind_groups[0].is_empty());
        assert_eq!(skinned_masked_shadow.bind_groups[1], entries[LOW_LAYOUT_MATERIAL]);
        assert_eq!(skinned_masked_shadow.bind_groups[2], entries[LOW_LAYOUT_SKIN]);
        assert_eq!(
            skinned_masked_shadow.bind_groups[3],
            entries[LOW_LAYOUT_SHADOW_PASS]
        );
        assert_eq!(skinned_masked_shadow.vertex_strides, vec![56, 64, 32]);
        assert!(skinned_masked_shadow.color_formats.is_empty());
        let skinned = LowPipelineKind::SkinnedOpaque.draw_desc(wgpu::TextureFormat::Rgba8Unorm);
        assert_eq!(skinned.vertex_strides, vec![56, 64, 32]);
        assert_eq!(skinned.vertex_attributes, 11);
        let post = LowPipelineKind::Copy.draw_desc(wgpu::TextureFormat::Rgba8Unorm);
        assert!(post.vertex_strides.is_empty() && post.bind_groups.len() == 1);
    }

    #[test]
    fn a_device_below_the_low_layouts_is_refused_before_anything_is_created() {
        let mut caps = WebCapabilities::webgl2_floor();
        caps.limits.max_bind_groups = 3;
        caps.limits.max_vertex_buffer_array_stride = 32;
        let refused = gate_low_pipelines(&caps, wgpu::TextureFormat::Rgba8Unorm);
        let names: Vec<&str> = refused.iter().map(|r| r.pipeline).collect();
        // Every forward pipeline has a 56-byte vertex stride; the four shadow pipelines also need
        // four groups. Only the post pipelines (no vertex buffers, one group) still fit.
        assert_eq!(
            names,
            vec![
                "vs_static+fs_opaque",
                "vs_static+fs_masked",
                "vs_static+fs_transparent",
                "vs_static+fs_water",
                "vs_skinned+fs_opaque",
                "vs_shadow+fs_shadow",
                "vs_shadow_masked+fs_shadow_masked",
                "vs_shadow_skinned+fs_shadow",
                "vs_shadow_skinned_masked+fs_shadow_masked",
            ]
        );
        assert!(refused.iter().all(|r| r.code == "web_low_pipeline_refused"));
        let shadow = &refused[5];
        assert!(
            shadow
                .violations
                .iter()
                .any(|v| v.kind == ViolationKind::TooManyBindGroups)
        );
        assert!(
            shadow
                .to_string()
                .starts_with("web_low_pipeline_refused: vs_shadow+fs_shadow: ")
        );
    }

    #[test]
    fn casters_map_to_their_shadow_pipeline_including_masked_palettes() {
        use LowDrawClass::{Masked, Opaque, Transparent, Water};
        assert_eq!(
            LowPipelineKind::shadow_for(Opaque, false),
            Some(LowPipelineKind::Shadow)
        );
        assert_eq!(
            LowPipelineKind::shadow_for(Opaque, true),
            Some(LowPipelineKind::ShadowSkinned)
        );
        assert_eq!(
            LowPipelineKind::shadow_for(Masked, false),
            Some(LowPipelineKind::ShadowMasked)
        );
        assert_eq!(
            LowPipelineKind::shadow_for(Masked, true),
            Some(LowPipelineKind::ShadowSkinnedMasked)
        );
        for palette in [false, true] {
            assert_eq!(LowPipelineKind::shadow_for(Transparent, palette), None);
            assert_eq!(LowPipelineKind::shadow_for(Water, palette), None);
        }
        // Every shadow pipeline is depth-only, and the two skinned ones read the skin stream.
        for kind in [Opaque, Masked]
            .into_iter()
            .filter_map(|c| LowPipelineKind::shadow_for(c, false))
        {
            assert!(kind.is_depth_only() && !kind.is_skinned());
        }
        for kind in [
            LowPipelineKind::ShadowSkinned,
            LowPipelineKind::ShadowSkinnedMasked,
        ] {
            assert!(kind.is_depth_only() && kind.is_skinned());
        }
    }

    #[test]
    fn draw_classes_map_to_pipelines_and_skinned_non_opaque_meshes_are_cpu_skinned() {
        use LowDrawClass::{Masked, Opaque, Transparent, Water};
        assert_eq!(
            LowPipelineKind::for_draw(Opaque, false),
            (LowPipelineKind::Opaque, false)
        );
        assert_eq!(
            LowPipelineKind::for_draw(Opaque, true),
            (LowPipelineKind::SkinnedOpaque, false)
        );
        assert_eq!(
            LowPipelineKind::for_draw(Masked, true),
            (LowPipelineKind::Masked, true)
        );
        assert_eq!(
            LowPipelineKind::for_draw(Transparent, true),
            (LowPipelineKind::Transparent, true)
        );
        assert_eq!(
            LowPipelineKind::for_draw(Water, false),
            (LowPipelineKind::Water, false)
        );
    }

    #[test]
    fn kib_web_low_skin_shadows_masked_palette_has_depth_skinned_material_shadow_pipeline() {
        use LowDrawClass::{Masked, Opaque, Transparent, Water};
        let kind = LowPipelineKind::shadow_for(Masked, true)
            .expect("alpha-tested palette-skinned caster must resolve to a Low shadow pipeline");
        assert!(kind.is_depth_only(), "{kind:?} must be depth-only");
        assert!(
            kind.is_skinned(),
            "{kind:?} must read the skin palette and stream"
        );
        assert_eq!(
            kind.group_layouts(),
            &[
                None,
                Some(LOW_LAYOUT_MATERIAL),
                Some(LOW_LAYOUT_SKIN),
                Some(LOW_LAYOUT_SHADOW_PASS),
            ],
            "{kind:?} must bind material at group 1, skin at group 2, and shadow pass at group 3"
        );
        let (vs, fs) = kind.entries();
        assert_eq!(fs, "fs_shadow_masked");
        assert!(
            low_entry_exists(&format!("{}:{vs}", kind.shader_file())),
            "{vs} must be registered in LOW_SHADERS"
        );
        assert_eq!(kind.vertex_buffers().len(), 3);
        let desc = kind.draw_desc(wgpu::TextureFormat::Rgba8Unorm);
        assert!(desc.color_formats.is_empty());
        assert_eq!(desc.vertex_strides, vec![56, 64, 32]);
        assert!(
            check_webgl2_draw(&desc, &WebCapabilities::webgl2_floor()).is_empty(),
            "{kind:?} must satisfy the WebGL2 downlevel floor"
        );
        // Static fallback and opaque palette shadow pipelines stay intact; blended classes never cast.
        assert_eq!(
            LowPipelineKind::shadow_for(Masked, false),
            Some(LowPipelineKind::ShadowMasked)
        );
        assert_eq!(
            LowPipelineKind::shadow_for(Opaque, true),
            Some(LowPipelineKind::ShadowSkinned)
        );
        for palette in [false, true] {
            assert_eq!(LowPipelineKind::shadow_for(Transparent, palette), None);
            assert_eq!(LowPipelineKind::shadow_for(Water, palette), None);
        }
    }
}
