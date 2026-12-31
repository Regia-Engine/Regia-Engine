// SPDX-License-Identifier: MPL-2.0
//! The browser Low tier's frame recorder (spec 141 § 3, ADR-11410).
//!
//! [`LowFrame`] owns the per-view resources of a Low frame and records one frame into a command
//! encoder with the [`LowPipelines`] set:
//!
//! 1. **Shadow atlas.** When the sun's cascades are on (`cascade_params.y > 0`), one depth-only
//!    pass renders the shadow casters into the two fixed cascades of one 2D depth atlas
//!    (cascade 0 left half, cascade 1 right half, the layout `sun_visibility` samples). Casters
//!    are opaque and alpha-tested draws with [`LowDraw::casts_shadow`], culled against each
//!    cascade's frustum (non-finite or negative-radius spheres stay unbounded, matching
//!    [`build_low_draw_list`]). Each caster's pipeline is [`LowPipelineKind::shadow_for`]: opaque
//!    casters draw with [`LowPipelineKind::Shadow`], palette-skinned opaque casters with
//!    [`LowPipelineKind::ShadowSkinned`] and their palette (the forward pose), static/CPU-skinned
//!    alpha-tested casters with [`LowPipelineKind::ShadowMasked`] and their material, and
//!    palette-skinned alpha-tested casters with [`LowPipelineKind::ShadowSkinnedMasked`] (both
//!    material and palette), so animated cut-out casters project only their kept texels at their
//!    skinned pose. [`LowFrameStats::shadow_palette_refused`] stays in the counter schema and
//!    remains zero for all shadow-casting classes.
//! 2. **Forward.** [`build_low_draw_list`] culls and orders the draws for the view's frustum
//!    (from `LowFrameUniform::view_proj`) and eye; the opaque and alpha-tested list is drawn
//!    first (grouped by pipeline, front to back), then the blended list (transparent and water,
//!    back to front). Each draw's pipeline is [`LowPipelineKind::for_draw`]. Only opaque meshes
//!    have a palette pipeline: a skinned alpha-tested, transparent or water mesh must be
//!    CPU-skinned by the caller ([`super::cpu_skin_positions`]) and submitted without a palette.
//!    A palette on such a draw is a content error; the draw is skipped and counted in
//!    [`LowFrameStats::palette_refused`], never drawn with the bind pose.
//! 3. **Post.** With [`LowPost::EdgeAa`] or [`LowPost::Copy`] the forward pass renders into an
//!    owned scene image of the target's size and a fullscreen pass writes the target; with
//!    [`LowPost::None`] the forward pass writes the target directly.
//!
//! The recorder writes its uniforms with `Queue::write_buffer`, which takes effect at the next
//! submit: submit the encoder before recording the next frame. On device or context loss the
//! [`super::WebGpuRecovery`] rebuild creates a new [`LowFrame`] with the new device; nothing in
//! it outlives its device.

use std::num::NonZeroU64;

use serde::Serialize;
use wgpu::util::DeviceExt as _;

use super::pipelines::{
    LOW_LAYOUT_FRAME, LOW_LAYOUT_MATERIAL, LOW_LAYOUT_POST, LOW_LAYOUT_SHADOW_PASS, LOW_LAYOUT_SKIN,
};
use super::uniforms::{
    LowFrameUniform, LowMaterialUniform, LowPostUniform, LowShadowPassUniform, LowSkinUniform,
};
use super::{
    LOW_SHADOW_CASCADES, LowDrawClass, LowDrawItem, LowDrawList, LowPipelineKind, LowPipelines,
    build_low_draw_list,
};
use crate::Frustum;

/// Settings of a [`LowFrame`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LowFrameConfig {
    /// Edge of one square shadow cascade in texels. The atlas is `2 × shadow_size` by
    /// `shadow_size`, clamped so its width fits the device's 2D texture limit.
    pub shadow_size: u32,
}

impl Default for LowFrameConfig {
    fn default() -> Self {
        Self { shadow_size: 1024 }
    }
}

/// The post pass of a Low frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LowPost {
    /// The forward pass writes the target; no post pass.
    None,
    /// The forward pass writes the scene image; a fullscreen copy writes the target.
    Copy,
    /// The forward pass writes the scene image; the luminance edge filter writes the target.
    EdgeAa {
        /// Local contrast (relative to the brightest neighbor) below which a pixel is untouched.
        threshold: f32,
        /// Blend strength of the filtered value, 0 to 1.
        strength: f32,
    },
}

/// A mesh's geometry: the vertex stream (`LOW_VERTEX_STRIDE` bytes per vertex) and optional
/// indices. `count` is the index count when indexed, else the vertex count.
#[derive(Clone, Copy, Debug)]
pub struct LowMesh<'a> {
    /// Vertices (position, normal, tangent, uv0, uv1).
    pub vertices: wgpu::BufferSlice<'a>,
    /// Indices and their format, or `None` for a non-indexed draw.
    pub indices: Option<(wgpu::BufferSlice<'a>, wgpu::IndexFormat)>,
    /// Indices (indexed) or vertices (non-indexed) to draw.
    pub count: u32,
}

/// A uniform-palette skin: the palette bind group ([`LowSkinPalette`]) and the per-vertex joint
/// stream (`LOW_SKIN_STRIDE` bytes per vertex).
#[derive(Clone, Copy, Debug)]
pub struct LowSkin<'a> {
    /// The palette, `@group(2)`.
    pub palette: &'a wgpu::BindGroup,
    /// Joint indices and weights, vertex buffer slot 2.
    pub vertices: wgpu::BufferSlice<'a>,
}

/// One draw the frame may record.
#[derive(Clone, Copy, Debug)]
pub struct LowDraw<'a> {
    /// Bounds, class, pipeline key and cull distance (the draw-list input).
    pub item: LowDrawItem,
    /// Geometry.
    pub mesh: LowMesh<'a>,
    /// Instances (`LOW_INSTANCE_STRIDE` bytes each), vertex buffer slot 1.
    pub instances: wgpu::BufferSlice<'a>,
    /// Instances to draw.
    pub instance_count: u32,
    /// The material, `@group(1)` ([`LowMaterial`]).
    pub material: &'a wgpu::BindGroup,
    /// The palette skin, for a skinned opaque mesh only.
    pub skin: Option<LowSkin<'a>>,
    /// Whether an opaque or alpha-tested draw renders into the shadow atlas.
    pub casts_shadow: bool,
}

/// One view to record: its frame block, its draws, the target and the post pass.
#[derive(Clone, Copy, Debug)]
pub struct LowView<'a> {
    /// The frame block (view-projection, camera, sun, cascades, fog, lights).
    pub frame: &'a LowFrameUniform,
    /// Every candidate draw; culling and ordering happen in the recorder.
    pub draws: &'a [LowDraw<'a>],
    /// The color target (the pipelines' color format, `RENDER_ATTACHMENT`).
    pub target: &'a wgpu::Texture,
    /// Clear color of the target.
    pub clear: wgpu::Color,
    /// The post pass.
    pub post: LowPost,
}

/// What one recorded frame drew: the counters the agent surface reports. Serializes with the
/// field names as keys and `post` as `"copy"`, `"edge_aa"` or `null`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct LowFrameStats {
    /// Whether the shadow pass ran (the sun's cascades are on).
    pub shadows: bool,
    /// Caster draws recorded per cascade.
    pub shadow_draws: [u32; LOW_SHADOW_CASCADES as usize],
    /// Palette-skinned casters skipped because no shadow pipeline existed for their class
    /// (retained for status-schema stability; both opaque and alpha-tested palette casters now
    /// cast shadows).
    pub shadow_palette_refused: u32,
    /// Opaque and alpha-tested draws recorded in the forward pass.
    pub opaque_draws: u32,
    /// Transparent and water draws recorded in the forward pass.
    pub blended_draws: u32,
    /// Instances recorded in the forward pass.
    pub instances: u64,
    /// Draws outside the view frustum.
    pub frustum_culled: u32,
    /// Draws beyond their cull distance.
    pub distance_culled: u32,
    /// Draws kept because their bounds are not finite (a content bug worth reporting).
    pub unbounded: u32,
    /// Non-opaque draws skipped because they carried a palette (see the module docs).
    pub palette_refused: u32,
    /// The post pipeline that wrote the target, if any.
    #[serde(serialize_with = "serialize_post")]
    pub post: Option<LowPipelineKind>,
}

/// The status name of a post pipeline.
fn post_name(kind: LowPipelineKind) -> &'static str {
    match kind {
        LowPipelineKind::Copy => "copy",
        LowPipelineKind::EdgeAa => "edge_aa",
        other => other.label(),
    }
}

fn serialize_post<S: serde::Serializer>(post: &Option<LowPipelineKind>, s: S) -> Result<S::Ok, S::Error> {
    post.map(post_name).serialize(s)
}

/// A frame the recorder refused. `code` is part of the agent protocol.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LowFrameError {
    /// `web_low_frame_target_format`, `web_low_frame_target_usage` or `web_low_frame_target_empty`.
    pub code: &'static str,
    /// What was wrong.
    pub detail: String,
}

impl std::fmt::Display for LowFrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.detail)
    }
}

impl std::error::Error for LowFrameError {}

/// Optional maps of a [`LowMaterial`]; a missing map binds the neutral default (white base,
/// flat normal, white occlusion/roughness/metallic so the factors apply unscaled, white emissive
/// so the emissive factor applies, black lightmap).
#[derive(Clone, Copy, Debug, Default)]
pub struct LowMaterialMaps<'a> {
    /// Base color (sRGB-decoded by its view format) and alpha.
    pub base_color: Option<&'a wgpu::TextureView>,
    /// Tangent-space normal map.
    pub normal: Option<&'a wgpu::TextureView>,
    /// r occlusion, g roughness, b metallic.
    pub occlusion_roughness_metallic: Option<&'a wgpu::TextureView>,
    /// Emissive color.
    pub emissive: Option<&'a wgpu::TextureView>,
    /// Baked lightmap (read when the material's `flags.x` is 1).
    pub lightmap: Option<&'a wgpu::TextureView>,
    /// Sampler for the four material maps; `None` = the frame's repeat/trilinear sampler.
    pub sampler: Option<&'a wgpu::Sampler>,
}

/// A material's uniform buffer and its `@group(1)` bind group.
#[derive(Debug)]
pub struct LowMaterial {
    buffer: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
}

impl LowMaterial {
    /// The bind group [`LowDraw::material`] takes.
    #[must_use]
    pub fn bind_group(&self) -> &wgpu::BindGroup {
        &self.bind_group
    }

    /// Replace the material's parameters (effective at the next submit).
    pub fn write(&self, queue: &wgpu::Queue, uniform: &LowMaterialUniform) {
        queue.write_buffer(&self.buffer, 0, bytemuck::bytes_of(uniform));
    }
}

/// A skin palette's uniform buffer and its `@group(2)` bind group.
#[derive(Debug)]
pub struct LowSkinPalette {
    buffer: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
}

impl LowSkinPalette {
    /// Create a palette holding `uniform`.
    #[must_use]
    pub fn new(device: &wgpu::Device, pipelines: &LowPipelines, uniform: &LowSkinUniform) -> Self {
        let buffer = uniform_buffer(device, "web low skin", bytemuck::bytes_of(uniform));
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("web low skin"),
            layout: pipelines.layout(LOW_LAYOUT_SKIN),
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: buffer.as_entire_binding(),
            }],
        });
        Self { buffer, bind_group }
    }

    /// The bind group [`LowSkin::palette`] takes.
    #[must_use]
    pub fn bind_group(&self) -> &wgpu::BindGroup {
        &self.bind_group
    }

    /// Replace the joint matrices (effective at the next submit).
    pub fn write(&self, queue: &wgpu::Queue, uniform: &LowSkinUniform) {
        queue.write_buffer(&self.buffer, 0, bytemuck::bytes_of(uniform));
    }
}

fn uniform_buffer(device: &wgpu::Device, label: &'static str, bytes: &[u8]) -> wgpu::Buffer {
    device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some(label),
        contents: bytes,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
    })
}

/// Edge of one cascade for a requested size and the device's 2D limit: at least 16 texels and
/// two cascades side by side within `max_dimension`.
fn cascade_edge(requested: u32, max_dimension: u32) -> u32 {
    requested.clamp(16, (max_dimension / LOW_SHADOW_CASCADES).max(16))
}

/// The forward pipeline of a draw, or `None` when a palette sits on a class without a palette
/// pipeline (the draw is refused, see the module docs).
fn forward_kind(class: LowDrawClass, has_palette: bool) -> Option<LowPipelineKind> {
    match LowPipelineKind::for_draw(class, has_palette) {
        (_, true) => None,
        (kind, false) => Some(kind),
    }
}

/// What the shadow pass does with a draw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Caster {
    /// Not a caster: transparent, water, or `casts_shadow` off.
    No,
    /// A caster with no matching shadow pipeline: refused and counted.
    Refused,
    /// Drawn with this shadow pipeline.
    Draw(LowPipelineKind),
}

fn shadow_caster(class: LowDrawClass, casts: bool, has_palette: bool) -> Caster {
    if !casts || !matches!(class, LowDrawClass::Opaque | LowDrawClass::Masked) {
        return Caster::No;
    }
    LowPipelineKind::shadow_for(class, has_palette).map_or(Caster::Refused, Caster::Draw)
}

/// The post pipeline and its uniform for `post` on a `width` × `height` target.
fn post_setup(post: LowPost, width: u32, height: u32) -> Option<(LowPipelineKind, LowPostUniform)> {
    let texel = [1.0 / width.max(1) as f32, 1.0 / height.max(1) as f32];
    match post {
        LowPost::None => None,
        LowPost::Copy => Some((
            LowPipelineKind::Copy,
            LowPostUniform {
                texel_threshold: [texel[0], texel[1], 0.0, 0.0],
                output: [0.0; 4],
            },
        )),
        LowPost::EdgeAa { threshold, strength } => Some((
            LowPipelineKind::EdgeAa,
            LowPostUniform {
                texel_threshold: [texel[0], texel[1], threshold.max(0.0), strength.clamp(0.0, 1.0)],
                output: [0.0; 4],
            },
        )),
    }
}

/// Scene image, depth target and post bind group of one target size.
#[derive(Debug)]
struct SizedTargets {
    width: u32,
    height: u32,
    depth: wgpu::TextureView,
    scene: wgpu::TextureView,
    post: wgpu::BindGroup,
}

/// The per-view resources of a Low frame and its recorder (see the module docs).
#[derive(Debug)]
pub struct LowFrame {
    frame_buffer: wgpu::Buffer,
    frame_group: wgpu::BindGroup,
    atlas: wgpu::TextureView,
    cascade_edge: u32,
    shadow_groups: Vec<(wgpu::Buffer, wgpu::BindGroup)>,
    post_buffer: wgpu::Buffer,
    linear_clamp: wgpu::Sampler,
    material_sampler: wgpu::Sampler,
    white: wgpu::TextureView,
    flat_normal: wgpu::TextureView,
    black: wgpu::TextureView,
    sized: Option<SizedTargets>,
    items: Vec<LowDrawItem>,
    list: LowDrawList,
}

fn texture_1x1(device: &wgpu::Device, queue: &wgpu::Queue, rgba: [u8; 4]) -> wgpu::TextureView {
    let texture = device.create_texture_with_data(
        queue,
        &wgpu::TextureDescriptor {
            label: Some("web low default map"),
            size: wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        },
        wgpu::util::TextureDataOrder::LayerMajor,
        &rgba,
    );
    texture.create_view(&wgpu::TextureViewDescriptor::default())
}

fn depth_texture(
    device: &wgpu::Device,
    label: &'static str,
    format: wgpu::TextureFormat,
    width: u32,
    height: u32,
    usage: wgpu::TextureUsages,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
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
        usage: usage | wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    })
}

fn depth_attachment(
    view: &wgpu::TextureView,
    format: wgpu::TextureFormat,
) -> wgpu::RenderPassDepthStencilAttachment<'_> {
    wgpu::RenderPassDepthStencilAttachment {
        view,
        depth_ops: Some(wgpu::Operations {
            load: wgpu::LoadOp::Clear(1.0),
            store: wgpu::StoreOp::Store,
        }),
        stencil_ops: format.has_stencil_aspect().then_some(wgpu::Operations {
            load: wgpu::LoadOp::Clear(0),
            store: wgpu::StoreOp::Discard,
        }),
    }
}

/// Record one draw. With `palette`, bind its skin palette (group 2) and skin stream (slot 2);
/// the caller only passes it for a skinned pipeline, whose draws all carry a skin.
fn record_draw(pass: &mut wgpu::RenderPass<'_>, draw: &LowDraw<'_>, palette: bool) {
    pass.set_vertex_buffer(0, draw.mesh.vertices);
    pass.set_vertex_buffer(1, draw.instances);
    if palette && let Some(skin) = draw.skin {
        pass.set_bind_group(2, skin.palette, &[]);
        pass.set_vertex_buffer(2, skin.vertices);
    }
    let instances = 0..draw.instance_count;
    match draw.mesh.indices {
        Some((indices, format)) => {
            pass.set_index_buffer(indices, format);
            pass.draw_indexed(0..draw.mesh.count, 0, instances);
        }
        None => pass.draw(0..draw.mesh.count, instances),
    }
}

fn pick_map<'a>(
    map: Option<&'a wgpu::TextureView>,
    default: &'a wgpu::TextureView,
) -> wgpu::BindingResource<'a> {
    wgpu::BindingResource::TextureView(map.unwrap_or(default))
}

fn mat4(m: &[[f32; 4]; 4]) -> regia_core::glam::Mat4 {
    regia_core::glam::Mat4::from_cols_array_2d(m)
}

impl LowFrame {
    /// Create the frame resources for `pipelines` on `device`.
    #[must_use]
    pub fn new(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        pipelines: &LowPipelines,
        config: LowFrameConfig,
    ) -> Self {
        let _span = tracing::debug_span!("web_low_frame_new").entered();
        let edge = cascade_edge(config.shadow_size, device.limits().max_texture_dimension_2d);
        let depth = pipelines.depth_format();
        let atlas_texture = depth_texture(
            device,
            "web low shadow atlas",
            depth,
            edge * LOW_SHADOW_CASCADES,
            edge,
            wgpu::TextureUsages::TEXTURE_BINDING,
        );
        let atlas = atlas_texture.create_view(&wgpu::TextureViewDescriptor::default());
        let atlas_sampled = atlas_texture.create_view(&wgpu::TextureViewDescriptor {
            label: Some("web low shadow atlas (depth)"),
            aspect: wgpu::TextureAspect::DepthOnly,
            ..Default::default()
        });
        let comparison = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("web low shadow"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            compare: Some(wgpu::CompareFunction::LessEqual),
            ..Default::default()
        });
        let linear_clamp = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("web low linear clamp"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let material_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("web low material"),
            address_mode_u: wgpu::AddressMode::Repeat,
            address_mode_v: wgpu::AddressMode::Repeat,
            address_mode_w: wgpu::AddressMode::Repeat,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Linear,
            ..Default::default()
        });
        let zero_frame: LowFrameUniform = bytemuck::Zeroable::zeroed();
        let frame_buffer = uniform_buffer(device, "web low frame", bytemuck::bytes_of(&zero_frame));
        let frame_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("web low frame"),
            layout: pipelines.layout(LOW_LAYOUT_FRAME),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: frame_buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&atlas_sampled),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&comparison),
                },
            ],
        });
        let shadow_groups = (0..LOW_SHADOW_CASCADES)
            .map(|_| {
                let buffer = uniform_buffer(
                    device,
                    "web low shadow pass",
                    bytemuck::bytes_of(&LowShadowPassUniform::default()),
                );
                let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("web low shadow pass"),
                    layout: pipelines.layout(LOW_LAYOUT_SHADOW_PASS),
                    entries: &[wgpu::BindGroupEntry {
                        binding: 0,
                        resource: buffer.as_entire_binding(),
                    }],
                });
                (buffer, group)
            })
            .collect();
        let post_buffer = uniform_buffer(
            device,
            "web low post",
            bytemuck::bytes_of(&LowPostUniform::default()),
        );
        Self {
            frame_buffer,
            frame_group,
            atlas,
            cascade_edge: edge,
            shadow_groups,
            post_buffer,
            linear_clamp,
            material_sampler,
            white: texture_1x1(device, queue, [255, 255, 255, 255]),
            flat_normal: texture_1x1(device, queue, [128, 128, 255, 255]),
            black: texture_1x1(device, queue, [0, 0, 0, 255]),
            sized: None,
            items: Vec::new(),
            list: LowDrawList::default(),
        }
    }

    /// Edge of one shadow cascade in texels, after the device clamp.
    #[must_use]
    pub fn cascade_edge(&self) -> u32 {
        self.cascade_edge
    }

    /// Create a material holding `uniform` and `maps` (defaults for missing maps).
    #[must_use]
    pub fn material(
        &self,
        device: &wgpu::Device,
        pipelines: &LowPipelines,
        uniform: &LowMaterialUniform,
        maps: &LowMaterialMaps<'_>,
    ) -> LowMaterial {
        let buffer = uniform_buffer(device, "web low material", bytemuck::bytes_of(uniform));
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("web low material"),
            layout: pipelines.layout(LOW_LAYOUT_MATERIAL),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: pick_map(maps.base_color, &self.white),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: pick_map(maps.normal, &self.flat_normal),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: pick_map(maps.occlusion_roughness_metallic, &self.white),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: pick_map(maps.emissive, &self.white),
                },
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: wgpu::BindingResource::Sampler(maps.sampler.unwrap_or(&self.material_sampler)),
                },
                wgpu::BindGroupEntry {
                    binding: 6,
                    resource: pick_map(maps.lightmap, &self.black),
                },
                wgpu::BindGroupEntry {
                    binding: 7,
                    resource: wgpu::BindingResource::Sampler(&self.linear_clamp),
                },
            ],
        });
        LowMaterial { buffer, bind_group }
    }

    fn ensure_size(&mut self, device: &wgpu::Device, pipelines: &LowPipelines, width: u32, height: u32) {
        if self
            .sized
            .as_ref()
            .is_some_and(|s| s.width == width && s.height == height)
        {
            return;
        }
        let depth = depth_texture(
            device,
            "web low depth",
            pipelines.depth_format(),
            width,
            height,
            wgpu::TextureUsages::empty(),
        )
        .create_view(&wgpu::TextureViewDescriptor::default());
        let scene = device
            .create_texture(&wgpu::TextureDescriptor {
                label: Some("web low scene"),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: pipelines.color_format(),
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            })
            .create_view(&wgpu::TextureViewDescriptor::default());
        let post = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("web low post"),
            layout: pipelines.layout(LOW_LAYOUT_POST),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: &self.post_buffer,
                        offset: 0,
                        size: NonZeroU64::new(size_of::<LowPostUniform>() as u64),
                    }),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&scene),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&self.linear_clamp),
                },
            ],
        });
        self.sized = Some(SizedTargets {
            width,
            height,
            depth,
            scene,
            post,
        });
    }

    /// Record one frame of `view` (see the module docs). Submit `encoder` before the next call.
    ///
    /// # Errors
    ///
    /// The target's format is not the pipelines' color format, it lacks `RENDER_ATTACHMENT`, or
    /// it is empty; nothing is recorded.
    pub fn record(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        pipelines: &LowPipelines,
        view: &LowView<'_>,
    ) -> Result<LowFrameStats, LowFrameError> {
        let LowView {
            frame,
            draws,
            target,
            clear,
            post,
        } = *view;
        let _span = tracing::trace_span!("web_low_frame", draws = draws.len()).entered();
        let (width, height) = (target.width(), target.height());
        if target.format() != pipelines.color_format() {
            return Err(LowFrameError {
                code: "web_low_frame_target_format",
                detail: format!(
                    "target is {:?}, the Low pipelines draw {:?}",
                    target.format(),
                    pipelines.color_format()
                ),
            });
        }
        if !target.usage().contains(wgpu::TextureUsages::RENDER_ATTACHMENT) {
            return Err(LowFrameError {
                code: "web_low_frame_target_usage",
                detail: "target lacks RENDER_ATTACHMENT".to_owned(),
            });
        }
        if width == 0 || height == 0 {
            return Err(LowFrameError {
                code: "web_low_frame_target_empty",
                detail: format!("target is {width}×{height}"),
            });
        }
        self.ensure_size(device, pipelines, width, height);
        let Some(sized) = self.sized.as_ref() else {
            return Err(LowFrameError {
                code: "web_low_frame_target_empty",
                detail: "no targets for the frame size".to_owned(),
            });
        };
        queue.write_buffer(&self.frame_buffer, 0, bytemuck::bytes_of(frame));
        let mut stats = LowFrameStats::default();
        let depth_format = pipelines.depth_format();

        // 1. Shadow atlas.
        stats.shadows = frame.cascade_params[1] > 0.0;
        if stats.shadows {
            let _span = tracing::trace_span!("web_low_shadow").entered();
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("web low shadow"),
                color_attachments: &[],
                depth_stencil_attachment: Some(depth_attachment(&self.atlas, depth_format)),
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            let edge = self.cascade_edge as f32;
            for (cascade, (buffer, group)) in self.shadow_groups.iter().enumerate() {
                let Some(view_proj) = frame.cascade_view_proj.get(cascade) else {
                    break;
                };
                queue.write_buffer(
                    buffer,
                    0,
                    bytemuck::bytes_of(&LowShadowPassUniform {
                        view_proj: *view_proj,
                    }),
                );
                let frustum = Frustum::from_view_proj(&mat4(view_proj));
                pass.set_viewport(cascade as f32 * edge, 0.0, edge, edge, 0.0, 1.0);
                let mut bound = None;
                for draw in draws {
                    let item = &draw.item;
                    let kind = match shadow_caster(item.class, draw.casts_shadow, draw.skin.is_some()) {
                        Caster::No => continue,
                        Caster::Refused => {
                            if cascade == 0 {
                                stats.shadow_palette_refused += 1;
                            }
                            continue;
                        }
                        Caster::Draw(kind) => kind,
                    };
                    let bounded = item.center.iter().all(|c| c.is_finite())
                        && item.radius.is_finite()
                        && item.radius >= 0.0;
                    if bounded && !frustum.intersects_sphere(item.center, item.radius) {
                        continue;
                    }
                    if bound != Some(kind) {
                        let Some(pipeline) = pipelines.pipeline(kind) else {
                            continue;
                        };
                        pass.set_pipeline(pipeline);
                        // Rebound with each pipeline: the four layouts differ at groups 1 and 2.
                        pass.set_bind_group(3, group, &[]);
                        bound = Some(kind);
                    }
                    if matches!(
                        kind,
                        LowPipelineKind::ShadowMasked | LowPipelineKind::ShadowSkinnedMasked
                    ) {
                        pass.set_bind_group(1, draw.material, &[]);
                    }
                    record_draw(&mut pass, draw, kind.is_skinned());
                    stats.shadow_draws[cascade] += 1;
                }
            }
        }

        // 2. Forward.
        self.items.clear();
        self.items.extend(draws.iter().map(|d| d.item));
        let eye = [frame.camera_time[0], frame.camera_time[1], frame.camera_time[2]];
        build_low_draw_list(
            &self.items,
            &Frustum::from_view_proj(&mat4(&frame.view_proj)),
            eye,
            &mut self.list,
        );
        stats.frustum_culled = self.list.frustum_culled;
        stats.distance_culled = self.list.distance_culled;
        stats.unbounded = self.list.unbounded;
        let post_pass = post_setup(post, width, height);
        let target_view = target.create_view(&wgpu::TextureViewDescriptor::default());
        {
            let _span = tracing::trace_span!("web_low_forward").entered();
            let color_view = if post_pass.is_some() {
                &sized.scene
            } else {
                &target_view
            };
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("web low forward"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: color_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(clear),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: Some(depth_attachment(&sized.depth, depth_format)),
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            let mut bound: Option<LowPipelineKind> = None;
            let order = self.list.opaque.iter().map(|&i| (i, false));
            let order = order.chain(self.list.blended.iter().map(|&i| (i, true)));
            for (index, blended) in order {
                let Some(draw) = draws.get(index as usize) else {
                    continue;
                };
                let Some(kind) = forward_kind(draw.item.class, draw.skin.is_some()) else {
                    stats.palette_refused += 1;
                    continue;
                };
                if bound != Some(kind) {
                    let Some(pipeline) = pipelines.pipeline(kind) else {
                        continue;
                    };
                    pass.set_pipeline(pipeline);
                    pass.set_bind_group(0, &self.frame_group, &[]);
                    bound = Some(kind);
                }
                pass.set_bind_group(1, draw.material, &[]);
                record_draw(&mut pass, draw, kind.is_skinned());
                if blended {
                    stats.blended_draws += 1;
                } else {
                    stats.opaque_draws += 1;
                }
                stats.instances += u64::from(draw.instance_count);
            }
        }

        // 3. Post.
        if let Some((kind, uniform)) = post_pass
            && let Some(pipeline) = pipelines.pipeline(kind)
        {
            let _span = tracing::trace_span!("web_low_post").entered();
            queue.write_buffer(&self.post_buffer, 0, bytemuck::bytes_of(&uniform));
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("web low post"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(clear),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &sized.post, &[]);
            pass.draw(0..3, 0..1);
            stats.post = Some(kind);
        }
        Ok(stats)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cascades_fit_the_device_and_never_vanish() {
        assert_eq!(cascade_edge(1024, 2048), 1024);
        assert_eq!(
            cascade_edge(2048, 2048),
            1024,
            "two cascades side by side fit 2048"
        );
        assert_eq!(cascade_edge(4, 2048), 16);
        assert_eq!(cascade_edge(1024, 8), 16);
        assert_eq!(LowFrameConfig::default().shadow_size, 1024);
    }

    #[test]
    fn palettes_only_draw_on_opaque_and_never_fall_back_to_the_bind_pose() {
        use LowDrawClass::{Masked, Opaque, Transparent, Water};
        assert_eq!(forward_kind(Opaque, false), Some(LowPipelineKind::Opaque));
        assert_eq!(forward_kind(Opaque, true), Some(LowPipelineKind::SkinnedOpaque));
        assert_eq!(forward_kind(Masked, false), Some(LowPipelineKind::Masked));
        for class in [Masked, Transparent, Water] {
            assert_eq!(forward_kind(class, true), None, "{class:?} with a palette");
        }
        assert_eq!(forward_kind(Water, false), Some(LowPipelineKind::Water));
    }

    #[test]
    fn opaque_masked_and_skinned_casters_render_into_the_atlas() {
        use LowDrawClass::{Masked, Opaque, Transparent, Water};
        assert_eq!(
            shadow_caster(Opaque, true, false),
            Caster::Draw(LowPipelineKind::Shadow)
        );
        assert_eq!(
            shadow_caster(Masked, true, false),
            Caster::Draw(LowPipelineKind::ShadowMasked)
        );
        assert_eq!(
            shadow_caster(Opaque, true, true),
            Caster::Draw(LowPipelineKind::ShadowSkinned)
        );
        assert_eq!(
            shadow_caster(Masked, true, true),
            Caster::Draw(LowPipelineKind::ShadowSkinnedMasked)
        );
        for palette in [false, true] {
            assert_eq!(shadow_caster(Opaque, false, palette), Caster::No);
            assert_eq!(shadow_caster(Masked, false, palette), Caster::No);
            assert_eq!(shadow_caster(Transparent, true, palette), Caster::No);
            assert_eq!(shadow_caster(Water, true, palette), Caster::No);
        }
    }

    #[test]
    fn post_modes_pick_their_pipeline_and_texel_size() {
        assert_eq!(post_setup(LowPost::None, 8, 8), None);
        let (kind, copy) =
            post_setup(LowPost::Copy, 8, 4).unwrap_or((LowPipelineKind::Opaque, LowPostUniform::default()));
        assert_eq!(kind, LowPipelineKind::Copy);
        assert_eq!(copy.texel_threshold, [0.125, 0.25, 0.0, 0.0]);
        let edge = post_setup(
            LowPost::EdgeAa {
                threshold: -1.0,
                strength: 3.0,
            },
            1280,
            720,
        );
        let Some((kind, edge)) = edge else {
            panic!("edge AA has a post pass");
        };
        assert_eq!(kind, LowPipelineKind::EdgeAa);
        assert_eq!(
            edge.texel_threshold[2..],
            [0.0, 1.0],
            "threshold and strength are clamped"
        );
        assert_eq!(
            post_setup(LowPost::Copy, 0, 0).map(|p| p.1.texel_threshold[0]),
            Some(1.0)
        );
    }

    #[test]
    fn frame_stats_serialize_with_their_field_names_and_the_post_name() {
        let stats = LowFrameStats {
            shadows: true,
            shadow_draws: [3, 1],
            palette_refused: 2,
            post: Some(LowPipelineKind::EdgeAa),
            ..LowFrameStats::default()
        };
        let json = serde_json::to_value(stats).unwrap_or_default();
        assert_eq!(json["shadows"], true);
        assert_eq!(json["shadow_draws"], serde_json::json!([3, 1]));
        assert_eq!(json["palette_refused"], 2);
        assert_eq!(json["post"], "edge_aa");
        let none = serde_json::to_value(LowFrameStats::default()).unwrap_or_default();
        assert!(none["post"].is_null());
        assert_eq!(none.as_object().map(serde_json::Map::len), Some(11));
        assert_eq!(post_name(LowPipelineKind::Copy), "copy");
    }

    #[test]
    fn frame_errors_carry_their_code() {
        let e = LowFrameError {
            code: "web_low_frame_target_format",
            detail: "x".to_owned(),
        };
        assert_eq!(e.to_string(), "web_low_frame_target_format: x");
    }

    #[test]
    fn kib_web_low_skin_shadows_caster_policy_and_refusals() {
        use LowDrawClass::{Masked, Opaque, Transparent, Water};
        let Caster::Draw(kind) = shadow_caster(Masked, true, true) else {
            panic!("alpha-tested palette-skinned caster must draw into the Low shadow atlas");
        };
        assert!(kind.is_depth_only() && kind.is_skinned());
        assert_eq!(
            shadow_caster(Masked, true, false),
            Caster::Draw(LowPipelineKind::ShadowMasked)
        );
        assert_eq!(
            shadow_caster(Opaque, true, true),
            Caster::Draw(LowPipelineKind::ShadowSkinned)
        );
        // Refusal: casts_shadow = false and non-casting classes never draw.
        assert_eq!(shadow_caster(Masked, false, true), Caster::No);
        assert_eq!(shadow_caster(Transparent, true, true), Caster::No);
        assert_eq!(shadow_caster(Water, true, true), Caster::No);
    }
}
