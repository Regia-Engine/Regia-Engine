// SPDX-License-Identifier: MPL-2.0
//! Raster caustics of thick glass under the sun, inside the translucency maps.
//!
//! The straight tint of [`super::translucent_shadow`] lets sunlight through glass without bending
//! it. With [`crate::FrameQuality::glass_caustics`] on, thick smooth glass casts its bent light
//! instead: nearby casters form up to [`MAX_GROUPS`] groups, each group is drawn from the sun into
//! a small surface buffer (front and back normals and depths, transmittance), one ray per texel is
//! refracted through both faces and followed through the cascade's opaque shadow map to the
//! surface it reaches, and the landed rays are splatted into a caustic layer per sun cascade
//! (`glass_caustics.wgsl`; sources in `docs/provenance.md`).
//!
//! The light only goes where the sun's visibility vouches for it: a ray whose glass is in shadow
//! carries nothing, a ray that runs into an opaque caster lands on it, and one that would have to
//! pass behind a caster is dropped. The cascade's transmittance layer marks the texels whose
//! straight light the caustic layer replaces (alpha 0), so no light is counted twice.
//!
//! Limits: the sun only, unskinned smooth glass, no normal maps, one refracting object per ray
//! (glass behind it tints but does not bend), and glass in a group wider than [`MAX_HALF_M`]
//! keeps its straight tint.

use regia_core::glam::camera::rh::proj::directx::orthographic;
use regia_core::glam::{Mat4, Vec2, Vec3};

use super::translucent_shadow::{
    CAUSTIC_VP_SLOT, COLOR_FORMAT, Caster, CasterKey, CasterLayouts, CasterPass, CasterShader,
    TranslucentPipes, VP_STRIDE, Variants, caster_pipeline, draw_casters, may_overlap,
};
use super::{depth_tex_entry, shader_module, shared_pipes_key, storage_entry};
use crate::RenderError;
use crate::compile_budget::CompileDevice as _;
use crate::paged_shadow::Aabb3;
use crate::parallel_finish::pass_cuts::SegmentedEncoder as _;

/// Caustic groups per frame (`GROUPS` in the shader): a 2 × 2 atlas.
pub(super) const MAX_GROUPS: usize = 4;
/// Edge of one group's square in the surface atlas, texels (`TILE` in the shader).
const TILE: u32 = 192;
/// Edge of the surface atlas.
const ATLAS: u32 = 2 * TILE;
/// Texels a group's box keeps free on each side of its square (the back face's bilinear reads).
const TILE_BORDER: u32 = 2;
/// Glass casters considered per frame, nearest the eye first.
const MAX_CASTERS: usize = 64;
/// Two separate groups merge to free a square only while the result is at most this half-extent.
const MERGE_HALF_M: f32 = 2.0;
/// Half-extent over which a group keeps the straight tint: its texels would be too coarse.
const MAX_HALF_M: f32 = 8.0;
/// How far sideways a bent ray is followed, in group half-extents.
const REACH_HALVES: f32 = 6.0;
/// Shortest sideways reach, metres.
const MIN_REACH_M: f32 = 0.25;
/// Depth kept free before and behind a group's box, metres.
const DEPTH_MARGIN_M: f32 = 0.05;
/// Rays per group.
const GROUP_RAYS: u32 = TILE * TILE;
/// Compute workgroups per side of a group (`@workgroup_size(8, 8, 1)`).
const GROUP_DISPATCH: u32 = TILE / 8;
/// Bytes of one `Photon` (two `vec4<f32>`).
const PHOTON_BYTES: u64 = 32;
/// Dynamic-offset stride of one cascade's [`CausticParams`].
const PARAMS_STRIDE: u64 = 768;
/// Name of the shared pipelines' key ([`shared_pipes_key`]).
pub(super) const PIPES_NAME: &str = "lab glass caustics";
/// Normals and index of refraction; also the irradiance sum.
const FLOAT_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
const DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;

/// Whether a frame of this quality forms caustics. The trimmed forward shader
/// ([`crate::shader_workarounds::sun_shadow_pcf_only`]) has no caustic lookup, so glass keeps its
/// straight tint there and no caustic pass runs.
pub(super) fn wanted(quality: &crate::FrameQuality) -> bool {
    quality.glass_caustics && !crate::shader_workarounds::sun_shadow_pcf_only()
}

/// `CausticParams` in `glass_caustics.wgsl`.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct CausticParams {
    cascade_vp: [[f32; 4]; 4],
    group_vp: [[[f32; 4]; 4]; MAX_GROUPS],
    group_inv: [[[f32; 4]; 4]; MAX_GROUPS],
    group_info: [[f32; 4]; MAX_GROUPS],
    to_light: [f32; 4],
    cascade: [f32; 4],
}

const _: () = assert!(size_of::<CausticParams>() as u64 <= PARAMS_STRIDE);

/// `Photon` in `glass_caustics.wgsl`. The buffer lives on the GPU only; the type is the contract.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Photon {
    land: [f32; 4],
    flux: [f32; 4],
}

const _: () = assert!(size_of::<Photon>() as u64 == PHOTON_BYTES);

/// Rust and WGSL struct rows of `glass_caustics.wgsl` (`shader_contract`).
pub(crate) fn contract_rows() -> Vec<crate::ContractRow> {
    vec![
        crate::contract_row!(
            "glass_caustics.wgsl",
            "CausticParams",
            CausticParams {
                cascade_vp,
                group_vp,
                group_inv,
                group_info,
                to_light,
                cascade,
            }
        ),
        crate::contract_row!("glass_caustics.wgsl", "Photon", Photon { land, flux }),
    ]
}

/// One caster that may bend the sun.
#[derive(Clone, Copy, Debug)]
pub(super) struct Member {
    /// Its index in the frame's caster list.
    pub(super) caster: usize,
    pub(super) aabb: Aabb3,
    /// Sun cascades it casts into (bit `i` = cascade `i`).
    pub(super) cascades: u8,
}

/// One group: a square of the surface atlas and the glass drawn into it.
#[derive(Clone, Copy, Debug)]
pub(super) struct Group {
    /// The sun's orthographic view of the group.
    pub(super) view_proj: [[f32; 4]; 4],
    inverse: [[f32; 4]; 4],
    /// Metres per surface texel.
    texel_m: f32,
    /// How far sideways a bent ray is followed, metres.
    reach_m: f32,
    /// World centre, and the radius of the group with the reach of its light.
    centre: Vec3,
    radius: f32,
    /// Cascades any member casts into.
    cascades: u8,
}

impl Group {
    /// Cascades any member casts into (bit `i` = cascade `i`).
    pub(super) fn cascades(&self) -> u8 {
        self.cascades
    }
}

/// The frame's caustic groups.
#[derive(Clone, Debug)]
pub(super) struct Plan {
    pub(super) groups: Vec<Group>,
    /// Each grouped caster and its group.
    pub(super) members: Vec<(usize, u8)>,
    /// Unit direction towards the sun.
    to_light: Vec3,
}

impl Plan {
    /// World sphere `[x, y, z, r]` around every group with the reach of its light: receivers
    /// outside the cylinder it sweeps away from the sun skip the caustic lookup.
    pub(super) fn sphere(&self) -> [f32; 4] {
        let mut min = Vec3::MAX;
        let mut max = Vec3::MIN;
        for group in &self.groups {
            min = min.min(group.centre - Vec3::splat(group.radius));
            max = max.max(group.centre + Vec3::splat(group.radius));
        }
        if min.x > max.x {
            return [0.0; 4];
        }
        let centre = (min + max) * 0.5;
        let radius = self
            .groups
            .iter()
            .map(|group| group.centre.distance(centre) + group.radius)
            .fold(0.0, f32::max);
        centre.extend(radius).to_array()
    }

    /// Whether any group casts into cascade `k`.
    fn casts_into(&self, k: usize) -> bool {
        self.groups
            .iter()
            .any(|group| group.cascades & (1 << k.min(7)) != 0)
    }
}

/// A group while it is being built, in the sun's axes relative to the eye: x and y across the
/// light, z along its travel.
#[derive(Clone, Debug)]
struct Cluster {
    min: Vec3,
    max: Vec3,
    cascades: u8,
    casters: Vec<usize>,
}

impl Cluster {
    fn half(&self) -> f32 {
        (self.max - self.min).truncate().max_element() * 0.5
    }

    fn centre(&self) -> Vec3 {
        (self.min + self.max) * 0.5
    }

    fn overlaps(&self, min: Vec3, max: Vec3) -> bool {
        self.min.x < max.x && min.x < self.max.x && self.min.y < max.y && min.y < self.max.y
    }

    fn absorb(&mut self, other: Self) {
        self.min = self.min.min(other.min);
        self.max = self.max.max(other.max);
        self.cascades |= other.cascades;
        self.casters.extend(other.casters);
    }
}

/// Merges clusters until no two overlap across the light: overlapping glass must share one surface
/// buffer, or the light through both would be carried twice.
fn merge_overlaps(clusters: &mut Vec<Cluster>) {
    let mut i = 0;
    while i < clusters.len() {
        let (min, max) = (clusters[i].min, clusters[i].max);
        match (i + 1..clusters.len()).find(|&j| clusters[j].overlaps(min, max)) {
            Some(j) => {
                let other = clusters.swap_remove(j);
                clusters[i].absorb(other);
                // The grown box may reach one already passed.
                i = 0;
            }
            None => i += 1,
        }
    }
}

/// The pair of clusters whose union is smallest, while that union is small enough to share.
fn closest_pair(clusters: &[Cluster]) -> Option<(usize, usize)> {
    let mut best: Option<(f32, usize, usize)> = None;
    for (i, a) in clusters.iter().enumerate() {
        for (j, b) in clusters.iter().enumerate().skip(i + 1) {
            let half = (a.max.max(b.max) - a.min.min(b.min)).truncate().max_element() * 0.5;
            if half <= MERGE_HALF_M && best.is_none_or(|(least, ..)| half < least) {
                best = Some((half, i, j));
            }
        }
    }
    best.map(|(_, i, j)| (i, j))
}

/// The sun's travel direction in a cascade's orthographic view-projection.
pub(super) fn light_travel(cascade_vp: &[[f32; 4]; 4]) -> Vec3 {
    Mat4::from_cols_array_2d(cascade_vp)
        .row(2)
        .truncate()
        .normalize_or(Vec3::NEG_Y)
}

/// Groups `members` for the sun travelling along `travel`. `tinting` holds every bounded
/// translucent caster: a group's depth range takes in those over or under it, whose tint its rays
/// carry too. `None` when nothing is left to bend.
pub(super) fn plan(members: &[Member], tinting: &[Aabb3], travel: Vec3, eye: Vec3) -> Option<Plan> {
    let view = crate::view_math::look_at_view(Vec3::ZERO, travel, Vec3::Y);
    // Rows of the rotation: the sun's axes, z flipped to grow along the light.
    let axes = [
        view.row(0).truncate(),
        view.row(1).truncate(),
        -view.row(2).truncate(),
    ];
    let project = |aabb: &Aabb3| {
        let (min, max) = (Vec3::from_array(aabb.min), Vec3::from_array(aabb.max));
        let (centre, half) = ((min + max) * 0.5 - eye, (max - min) * 0.5);
        let c = Vec3::from_array(axes.map(|axis| axis.dot(centre)));
        let h = Vec3::from_array(axes.map(|axis| axis.abs().dot(half)));
        (c - h, c + h)
    };
    let mut clusters: Vec<Cluster> = members
        .iter()
        .filter(|member| member.cascades != 0)
        .filter_map(|member| {
            let (min, max) = project(&member.aabb);
            (min.is_finite() && max.is_finite()).then(|| Cluster {
                min,
                max,
                cascades: member.cascades,
                casters: vec![member.caster],
            })
        })
        .collect();
    let nearest = |a: &Cluster, b: &Cluster| {
        a.centre()
            .length_squared()
            .total_cmp(&b.centre().length_squared())
            .then_with(|| a.casters.first().cmp(&b.casters.first()))
    };
    clusters.sort_by(nearest);
    clusters.truncate(MAX_CASTERS);
    merge_overlaps(&mut clusters);
    while clusters.len() > MAX_GROUPS {
        let Some((i, j)) = closest_pair(&clusters) else {
            break;
        };
        let other = clusters.swap_remove(j);
        clusters[i].absorb(other);
        merge_overlaps(&mut clusters);
    }
    clusters.retain(|cluster| cluster.half() <= MAX_HALF_M);
    clusters.sort_by(nearest);
    clusters.truncate(MAX_GROUPS);
    if clusters.is_empty() {
        return None;
    }

    let mut out = Plan {
        groups: Vec::with_capacity(clusters.len()),
        members: Vec::new(),
        to_light: -travel,
    };
    for (index, cluster) in clusters.iter().enumerate() {
        let (mut near, mut far) = (cluster.min.z, cluster.max.z);
        for aabb in tinting {
            let (min, max) = project(aabb);
            if cluster.overlaps(min, max) {
                near = near.min(min.z);
                far = far.max(max.z);
            }
        }
        let local = cluster.centre();
        let centre = eye + axes[0] * local.x + axes[1] * local.y + axes[2] * local.z;
        let half = cluster.half().max(0.01);
        let square = half * TILE as f32 / (TILE - 2 * TILE_BORDER) as f32;
        let projection = orthographic(
            -square,
            square,
            -square,
            square,
            near - local.z - DEPTH_MARGIN_M,
            far - local.z + DEPTH_MARGIN_M,
        );
        let view_proj = projection * view * Mat4::from_translation(-centre);
        let reach_m = (half * REACH_HALVES).max(MIN_REACH_M);
        let extent: Vec2 = (cluster.max - cluster.min).truncate() * 0.5;
        out.groups.push(Group {
            view_proj: view_proj.to_cols_array_2d(),
            inverse: view_proj.inverse().to_cols_array_2d(),
            texel_m: 2.0 * square / TILE as f32,
            reach_m,
            centre,
            radius: extent.length() + reach_m,
            cascades: cluster.cascades,
        });
        out.members
            .extend(cluster.casters.iter().map(|&caster| (caster, index as u8)));
    }
    Some(out)
}

/// One surface variant's pipelines, `[culled, cull none]` where a caster's faces matter.
#[derive(Clone)]
struct SurfaceSet {
    /// The faces towards the sun, nearest first.
    front: [wgpu::RenderPipeline; 2],
    /// The faces away from the sun, nearest first.
    back: wgpu::RenderPipeline,
    /// The cascade's transmittance product with the caustic mark (`fs_color_caustic`).
    marked: [wgpu::RenderPipeline; 2],
}

/// The caustic pipelines, built once per device when a frame or its warm first asks.
#[derive(Clone)]
pub(super) struct CausticPipes {
    surfaces: Variants<SurfaceSet>,
    photons: wgpu::ComputePipeline,
    photons_bgl: wgpu::BindGroupLayout,
    splat: wgpu::RenderPipeline,
    splat_bgl: wgpu::BindGroupLayout,
    encode: wgpu::RenderPipeline,
    encode_bgl: wgpu::BindGroupLayout,
}

fn params_entry(visibility: wgpu::ShaderStages) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding: 0,
        visibility,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: true,
            min_binding_size: wgpu::BufferSize::new(size_of::<CausticParams>() as u64),
        },
        count: None,
    }
}

/// A texture read with `textureLoad` only.
fn load_entry(binding: u32, visibility: wgpu::ShaderStages) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: false },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    }
}

impl CausticPipes {
    fn new(d: &wgpu::Device, layouts: &CasterLayouts) -> Result<Self, RenderError> {
        let _span = tracing::info_span!("glass_caustics_pipelines").entered();
        let surfaces = Variants::new(d, layouts, true, |shader| Ok(surface_set(d, shader)))?;
        let module = shader_module(
            d,
            "glass caustics",
            include_str!("../../shaders/glass_caustics.wgsl"),
            "glass_caustics.wgsl",
            std::collections::HashMap::new(),
        )?;
        let compute = wgpu::ShaderStages::COMPUTE;
        let compute_depth = |binding| wgpu::BindGroupLayoutEntry {
            visibility: compute,
            ..depth_tex_entry(binding)
        };
        let layout = |label: &str, entries: &[wgpu::BindGroupLayoutEntry]| {
            let bgl = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some(label),
                entries,
            });
            let layout = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some(label),
                bind_group_layouts: &[Some(&bgl)],
                immediate_size: 0,
            });
            (bgl, layout)
        };
        let (photons_bgl, photons_layout) = layout(
            "glass caustic rays",
            &[
                params_entry(compute),
                load_entry(1, compute),
                compute_depth(2),
                load_entry(3, compute),
                compute_depth(4),
                load_entry(5, compute),
                compute_depth(6),
                storage_entry(7, compute, false),
            ],
        );
        let (splat_bgl, splat_layout) = layout(
            "glass caustic splat",
            &[
                params_entry(wgpu::ShaderStages::VERTEX_FRAGMENT),
                depth_tex_entry(6),
                storage_entry(8, wgpu::ShaderStages::VERTEX, true),
            ],
        );
        let (encode_bgl, encode_layout) = layout(
            "glass caustic encode",
            &[load_entry(9, wgpu::ShaderStages::FRAGMENT)],
        );
        let photons = d.compile_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("glass caustic rays"),
            layout: Some(&photons_layout),
            module: &module,
            entry_point: Some("cs_photons"),
            compilation_options: Default::default(),
            cache: crate::pipeline_cache::cache_for(d).as_deref(),
        });
        let screen = |label: &str,
                      layout: &wgpu::PipelineLayout,
                      [vertex, fragment]: [&str; 2],
                      topology: wgpu::PrimitiveTopology,
                      format: wgpu::TextureFormat,
                      blend: Option<wgpu::BlendState>| {
            d.compile_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(label),
                layout: Some(layout),
                vertex: wgpu::VertexState {
                    module: &module,
                    entry_point: Some(vertex),
                    buffers: &[],
                    compilation_options: Default::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: &module,
                    entry_point: Some(fragment),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                    compilation_options: Default::default(),
                }),
                primitive: wgpu::PrimitiveState {
                    topology,
                    ..Default::default()
                },
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                multiview_mask: None,
                cache: crate::pipeline_cache::cache_for(d).as_deref(),
            })
        };
        let add = wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::One,
            dst_factor: wgpu::BlendFactor::One,
            operation: wgpu::BlendOperation::Add,
        };
        let splat = screen(
            "glass caustic splat",
            &splat_layout,
            ["vs_splat", "fs_splat"],
            wgpu::PrimitiveTopology::TriangleStrip,
            FLOAT_FORMAT,
            Some(wgpu::BlendState {
                color: add,
                alpha: add,
            }),
        );
        let encode = screen(
            "glass caustic encode",
            &encode_layout,
            ["vs_full", "fs_encode"],
            wgpu::PrimitiveTopology::TriangleList,
            COLOR_FORMAT,
            None,
        );
        Ok(Self {
            surfaces,
            photons,
            photons_bgl,
            splat,
            splat_bgl,
            encode,
            encode_bgl,
        })
    }

    /// The device's caustic pipelines, compiled on the first request.
    pub(super) fn shared(
        d: &wgpu::Device,
        shared: &crate::device_pipelines::DevicePipelines,
        translucent: &TranslucentPipes,
    ) -> Result<Self, RenderError> {
        shared
            .get_or_create(shared_pipes_key(PIPES_NAME), || {
                Self::new(d, translucent.layouts()).map_err(|e| e.to_string())
            })
            .map_err(RenderError::Shader)
    }

    /// The cascade's transmittance pipeline for a caster the caustic layer carries.
    pub(super) fn marked_color(&self, key: CasterKey) -> &wgpu::RenderPipeline {
        &self.surfaces.pick(key).marked[usize::from(key.double_sided)]
    }
}

/// The surface and marked-transmittance pipelines of one variant.
fn surface_set(d: &wgpu::Device, shader: &CasterShader) -> SurfaceSet {
    let surface = |label, cull| {
        let pass = CasterPass {
            label,
            vertex: "vs_caustic",
            fragment: "fs_caustic_surface",
            format: FLOAT_FORMAT,
            multiply: false,
            write_mask: wgpu::ColorWrites::ALL,
            nearest: true,
            cull,
        };
        caster_pipeline(d, shader, &pass)
    };
    let marked = |cull| {
        let pass = CasterPass {
            label: "translucent shadow caustic color",
            vertex: "vs_main",
            fragment: "fs_color_caustic",
            format: COLOR_FORMAT,
            multiply: true,
            write_mask: wgpu::ColorWrites::ALL,
            nearest: false,
            cull,
        };
        caster_pipeline(d, shader, &pass)
    };
    let culled = Some(wgpu::Face::Back);
    SurfaceSet {
        front: [
            surface("glass caustic front", culled),
            surface("glass caustic front", None),
        ],
        back: surface("glass caustic back", Some(wgpu::Face::Front)),
        marked: [marked(culled), marked(None)],
    }
}

/// The caustic targets of one renderer and the switch the frame last asked with.
#[derive(Default)]
pub(super) struct CausticState {
    /// The host's last frame asks for caustics (its warm builds the pipelines).
    pub(super) requested: bool,
    targets: Option<Targets>,
}

impl CausticState {
    /// Takes the frame's switch; off drops the targets. Only a main-view frame says what the host
    /// asks for: a probe face or a texture view renders without caustics whatever the profile.
    pub(super) fn request(&mut self, on: bool, main_view: bool) {
        if main_view {
            self.requested = on;
        }
        if !on {
            self.targets = None;
        }
    }
}

/// What the surface, ray and splat passes write.
struct Targets {
    front_normal: wgpu::TextureView,
    front_depth: wgpu::TextureView,
    back_normal: wgpu::TextureView,
    back_depth: wgpu::TextureView,
    transmittance: wgpu::TextureView,
    photons: wgpu::Buffer,
    params: wgpu::Buffer,
    params_bytes: Vec<u8>,
    /// The irradiance sum of the cascade being drawn, at the caustic layer's size.
    irradiance: wgpu::TextureView,
    layer_edge: u32,
    encode_bg: wgpu::BindGroup,
    /// Per cascade the ray and splat groups over the opaque map view they were built with.
    cascades: Vec<Option<CascadeBinds>>,
}

struct CascadeBinds {
    opaque: wgpu::TextureView,
    photons: wgpu::BindGroup,
    splat: wgpu::BindGroup,
}

impl Targets {
    fn new(d: &wgpu::Device, pipes: &CausticPipes, layer_edge: u32) -> Self {
        let target = |label: &str, edge: u32, format: wgpu::TextureFormat| {
            d.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width: edge,
                    height: edge,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            })
            .create_view(&Default::default())
        };
        let irradiance = target("glass caustic irradiance", layer_edge, FLOAT_FORMAT);
        let encode_bg =
            crate::device::TrackedDevice::observe(d).create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("glass caustic encode"),
                layout: &pipes.encode_bgl,
                entries: &[wgpu::BindGroupEntry {
                    binding: 9,
                    resource: wgpu::BindingResource::TextureView(&irradiance),
                }],
            });
        Self {
            front_normal: target("glass caustic front normal", ATLAS, FLOAT_FORMAT),
            front_depth: target("glass caustic front depth", ATLAS, DEPTH_FORMAT),
            back_normal: target("glass caustic back normal", ATLAS, FLOAT_FORMAT),
            back_depth: target("glass caustic back depth", ATLAS, DEPTH_FORMAT),
            transmittance: target("glass caustic transmittance", ATLAS, COLOR_FORMAT),
            photons: d.create_buffer(&wgpu::BufferDescriptor {
                label: Some("glass caustic rays"),
                size: MAX_GROUPS as u64 * u64::from(GROUP_RAYS) * PHOTON_BYTES,
                usage: wgpu::BufferUsages::STORAGE,
                mapped_at_creation: false,
            }),
            params: d.create_buffer(&wgpu::BufferDescriptor {
                label: Some("glass caustic params"),
                size: PARAMS_STRIDE * u64::from(crate::forward::CASCADE_COUNT),
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }),
            params_bytes: Vec::new(),
            irradiance,
            layer_edge,
            encode_bg,
            cascades: (0..crate::forward::CASCADE_COUNT).map(|_| None).collect(),
        }
    }

    /// Rebuilds cascade `k`'s groups when its opaque map is another view.
    fn bind_cascade(&mut self, d: &wgpu::Device, pipes: &CausticPipes, k: usize, opaque: &wgpu::TextureView) {
        if self.cascades[k]
            .as_ref()
            .is_some_and(|binds| binds.opaque == *opaque)
        {
            return;
        }
        let params = wgpu::BindGroupEntry {
            binding: 0,
            resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                buffer: &self.params,
                offset: 0,
                size: wgpu::BufferSize::new(size_of::<CausticParams>() as u64),
            }),
        };
        let view = |binding, view| wgpu::BindGroupEntry {
            binding,
            resource: wgpu::BindingResource::TextureView(view),
        };
        let device = crate::device::TrackedDevice::observe(d);
        let photons = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("glass caustic rays"),
            layout: &pipes.photons_bgl,
            entries: &[
                params.clone(),
                view(1, &self.front_normal),
                view(2, &self.front_depth),
                view(3, &self.back_normal),
                view(4, &self.back_depth),
                view(5, &self.transmittance),
                view(6, opaque),
                wgpu::BindGroupEntry {
                    binding: 7,
                    resource: self.photons.as_entire_binding(),
                },
            ],
        });
        let splat = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("glass caustic splat"),
            layout: &pipes.splat_bgl,
            entries: &[
                params,
                view(6, opaque),
                wgpu::BindGroupEntry {
                    binding: 8,
                    resource: self.photons.as_entire_binding(),
                },
            ],
        });
        self.cascades[k] = Some(CascadeBinds {
            opaque: opaque.clone(),
            photons,
            splat,
        });
    }
}

/// The frame's groups and the opaque sun maps their rays are tested against.
#[derive(Clone, Copy)]
pub(super) struct CausticFrame<'a> {
    pub(super) plan: &'a Plan,
    /// The opaque cascade maps, one view per layer.
    pub(super) opaque: &'a [wgpu::TextureView],
    /// Edge of the opaque cascade maps, texels.
    pub(super) opaque_edge: u32,
}

/// Where the caustic passes draw, and with what.
pub(super) struct CausticTargets<'a> {
    pub(super) translucent: &'a TranslucentPipes,
    pub(super) caustic: &'a CausticPipes,
    /// Group 0 of the caster pipelines, with the groups' matrices from [`CAUSTIC_VP_SLOT`].
    pub(super) vp: &'a wgpu::BindGroup,
    /// The caustic layer of each translucent cascade.
    pub(super) layers: &'a [wgpu::TextureView],
    pub(super) layer_edge: u32,
    /// Light view-projection per translucent cascade.
    pub(super) cascades: &'a [[[f32; 4]; 4]],
    pub(super) casters: &'a [Caster<'a>],
    pub(super) texture_table: Option<&'a wgpu::BindGroup>,
}

fn params_of(plan: &Plan, k: usize, vp: &[[f32; 4]; 4], opaque_edge: u32, layer_edge: u32) -> CausticParams {
    let mut params: CausticParams = bytemuck::Zeroable::zeroed();
    let m = Mat4::from_cols_array_2d(vp);
    // An orthographic cascade is 2 clip units across: metres per clip unit = 1 / |row 0|.
    let side = 2.0 / m.row(0).truncate().length().max(1e-12);
    params.cascade_vp = *vp;
    for (i, group) in plan.groups.iter().take(MAX_GROUPS).enumerate() {
        let live = group.cascades & (1 << k.min(7)) != 0;
        params.group_vp[i] = group.view_proj;
        params.group_inv[i] = group.inverse;
        params.group_info[i] = [group.reach_m, group.texel_m, f32::from(u8::from(live)), 0.0];
    }
    params.to_light = plan.to_light.extend(layer_edge as f32).to_array();
    params.cascade = [
        side / opaque_edge.max(1) as f32,
        m.row(2).truncate().length(),
        opaque_edge as f32,
        side / layer_edge.max(1) as f32,
    ];
    params
}

/// The texel rect `[x, y, w, h]` of cascade `k`'s caustic layer its groups' light can reach.
fn landing_rect(plan: &Plan, k: usize, vp: &[[f32; 4]; 4], edge: u32) -> Option<[u32; 4]> {
    let m = Mat4::from_cols_array_2d(vp);
    let scale = m.row(0).truncate().length();
    let (mut min, mut max) = (Vec2::MAX, Vec2::MIN);
    for group in &plan.groups {
        if group.cascades & (1 << k.min(7)) == 0 {
            continue;
        }
        let ndc = m.transform_point3(group.centre).truncate();
        let at = Vec2::new(ndc.x * 0.5 + 0.5, 0.5 - ndc.y * 0.5);
        let r = Vec2::splat(group.radius * scale * 0.5);
        min = min.min(at - r);
        max = max.max(at + r);
    }
    let size = edge as f32;
    // A splat reaches a few texels past the ray it belongs to.
    let lo = (min * size - 16.0).floor().clamp(Vec2::ZERO, Vec2::splat(size));
    let hi = (max * size + 16.0).ceil().clamp(Vec2::ZERO, Vec2::splat(size));
    let (x, y) = (lo.x as u32, lo.y as u32);
    let (w, h) = ((hi.x as u32).saturating_sub(x), (hi.y as u32).saturating_sub(y));
    (w > 0 && h > 0).then_some([x, y, w, h])
}

/// A pass over the surface atlas.
fn begin_surface<'e>(
    encoder: &'e mut wgpu::CommandEncoder,
    label: &str,
    color: &wgpu::TextureView,
    clear: wgpu::Color,
    depth: &wgpu::TextureView,
    keep_depth: bool,
) -> wgpu::RenderPass<'e> {
    encoder.segmented_render_pass(&wgpu::RenderPassDescriptor {
        label: Some(label),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view: color,
            depth_slice: None,
            resolve_target: None,
            ops: wgpu::Operations {
                load: wgpu::LoadOp::Clear(clear),
                store: wgpu::StoreOp::Store,
            },
        })],
        depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
            view: depth,
            depth_ops: Some(wgpu::Operations {
                load: if keep_depth {
                    wgpu::LoadOp::Load
                } else {
                    wgpu::LoadOp::Clear(1.0)
                },
                store: wgpu::StoreOp::Store,
            }),
            stencil_ops: None,
        }),
        timestamp_writes: None,
        ..Default::default()
    })
}

/// A pass over one colour target, cleared to zero.
fn begin_clear<'e>(
    encoder: &'e mut wgpu::CommandEncoder,
    label: &str,
    color: &wgpu::TextureView,
) -> wgpu::RenderPass<'e> {
    encoder.segmented_render_pass(&wgpu::RenderPassDescriptor {
        label: Some(label),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view: color,
            depth_slice: None,
            resolve_target: None,
            ops: wgpu::Operations {
                load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                store: wgpu::StoreOp::Store,
            },
        })],
        depth_stencil_attachment: None,
        timestamp_writes: None,
        ..Default::default()
    })
}

/// Records the caustic layers: the groups' surfaces once, then per cascade the rays, their splats
/// and the packed layer. Every active layer is cleared, so nothing stale stays.
pub(super) fn record(
    d: &wgpu::Device,
    encoder: &mut wgpu::CommandEncoder,
    belt: &mut crate::staging::StagingBelt,
    state: &mut CausticState,
    frame: &CausticFrame<'_>,
    out: &CausticTargets<'_>,
) {
    let _span = tracing::info_span!("glass_caustics").entered();
    let _crumb = crate::breadcrumbs::frame_pass("glass_caustics");
    let pipes = out.caustic;
    let plan = frame.plan;
    if state
        .targets
        .as_ref()
        .is_none_or(|targets| targets.layer_edge != out.layer_edge)
    {
        state.targets = Some(Targets::new(d, pipes, out.layer_edge));
    }
    let Some(targets) = state.targets.as_mut() else {
        return;
    };
    let cascades = out
        .cascades
        .len()
        .min(out.layers.len())
        .min(frame.opaque.len())
        .min(targets.cascades.len());

    let mut bytes = vec![0u8; PARAMS_STRIDE as usize * targets.cascades.len()];
    for (k, vp) in out.cascades.iter().take(cascades).enumerate() {
        let params = params_of(plan, k, vp, frame.opaque_edge, out.layer_edge);
        let at = k * PARAMS_STRIDE as usize;
        bytes[at..at + size_of::<CausticParams>()].copy_from_slice(bytemuck::bytes_of(&params));
    }
    belt.write_if_changed(d, encoder, &targets.params, &bytes, &mut targets.params_bytes);

    let groups = plan.groups.len().min(MAX_GROUPS);
    let glass_of = |g: usize| -> Vec<&Caster<'_>> {
        out.casters
            .iter()
            .filter(|caster| caster.caustic_group == Some(g as u8))
            .collect()
    };
    let enter = |pass: &mut wgpu::RenderPass<'_>, g: usize| {
        let (x, y) = ((g as u32 & 1) * TILE, (g as u32 >> 1) * TILE);
        pass.set_viewport(x as f32, y as f32, TILE as f32, TILE as f32, 0.0, 1.0);
        pass.set_scissor_rect(x, y, TILE, TILE);
        pass.set_bind_group(0, out.vp, &[((CAUSTIC_VP_SLOT + g) as u64 * VP_STRIDE) as u32]);
    };
    {
        let mut pass = begin_surface(
            encoder,
            "glass caustic front",
            &targets.front_normal,
            wgpu::Color::TRANSPARENT,
            &targets.front_depth,
            false,
        );
        for g in 0..groups {
            enter(&mut pass, g);
            draw_casters(&mut pass, out.texture_table, &glass_of(g), |key| {
                &pipes.surfaces.pick(key).front[usize::from(key.double_sided)]
            });
        }
    }
    {
        // Every translucent layer over the group tints its light, whether or not it bends it.
        let mut pass = begin_surface(
            encoder,
            "glass caustic transmittance",
            &targets.transmittance,
            wgpu::Color::WHITE,
            &targets.front_depth,
            true,
        );
        for (g, group) in plan.groups.iter().take(groups).enumerate() {
            let list: Vec<&Caster<'_>> = out
                .casters
                .iter()
                .filter(|caster| {
                    caster
                        .aabb
                        .as_ref()
                        .is_none_or(|aabb| may_overlap(aabb, &group.view_proj))
                })
                .collect();
            enter(&mut pass, g);
            draw_casters(&mut pass, out.texture_table, &list, |key| {
                out.translucent.color(key)
            });
        }
    }
    {
        let mut pass = begin_surface(
            encoder,
            "glass caustic back",
            &targets.back_normal,
            wgpu::Color::TRANSPARENT,
            &targets.back_depth,
            false,
        );
        for g in 0..groups {
            enter(&mut pass, g);
            draw_casters(&mut pass, out.texture_table, &glass_of(g), |key| {
                &pipes.surfaces.pick(key).back
            });
        }
    }

    for (k, vp) in out.cascades.iter().take(cascades).enumerate() {
        let region = plan
            .casts_into(k)
            .then(|| landing_rect(plan, k, vp, out.layer_edge))
            .flatten();
        let Some([x, y, w, h]) = region else {
            drop(begin_clear(encoder, "glass caustic encode", &out.layers[k]));
            continue;
        };
        targets.bind_cascade(d, pipes, k, &frame.opaque[k]);
        let Some(binds) = targets.cascades[k].as_ref() else {
            continue;
        };
        let offset = [(k as u64 * PARAMS_STRIDE) as u32];
        {
            let mut pass = encoder.segmented_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("glass caustic rays"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&pipes.photons);
            pass.set_bind_group(0, &binds.photons, &offset);
            pass.dispatch_workgroups(GROUP_DISPATCH, GROUP_DISPATCH, groups as u32);
        }
        {
            let mut pass = begin_clear(encoder, "glass caustic splat", &targets.irradiance);
            pass.set_scissor_rect(x, y, w, h);
            pass.set_pipeline(&pipes.splat);
            pass.set_bind_group(0, &binds.splat, &offset);
            pass.draw(0..4, 0..groups as u32 * GROUP_RAYS);
        }
        let mut pass = begin_clear(encoder, "glass caustic encode", &out.layers[k]);
        pass.set_scissor_rect(x, y, w, h);
        pass.set_pipeline(&pipes.encode);
        pass.set_bind_group(0, &targets.encode_bg, &[]);
        pass.draw(0..3, 0..1);
    }
}

impl super::FrameRenderer {
    /// Builds the caustic pipelines ahead of play (the `glass_caustics` warm key). Nothing unless
    /// the warm's profile asked for caustics.
    pub(super) fn prewarm_glass_caustics(
        &mut self,
        device: &crate::RenderDevice,
    ) -> Result<usize, RenderError> {
        if !self.translucent_maps.caustics.requested {
            return Ok(0);
        }
        let Some(pipes) = self.pipes.as_ref() else {
            return Ok(0);
        };
        CausticPipes::shared(&device.device, device.shared_pipelines(), &pipes.translucent)?;
        // Five pipelines per caster variant, then the ray, splat and encode passes.
        Ok(pipes.translucent.variant_count() * 5 + 3)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cube(caster: usize, centre: [f32; 3], half: f32) -> Member {
        Member {
            caster,
            aabb: Aabb3 {
                min: centre.map(|c| c - half),
                max: centre.map(|c| c + half),
            },
            cascades: 1,
        }
    }

    /// A probe face or a texture view (caustics off in its quality) does not turn the warm key off.
    #[test]
    fn a_capture_frame_keeps_what_the_host_asked() {
        let mut state = CausticState::default();
        state.request(true, true);
        state.request(false, false);
        assert!(state.requested, "a capture says nothing about the host's frames");
        state.request(false, true);
        assert!(!state.requested, "the host's own frame does");
        state.request(true, false);
        assert!(!state.requested);
    }

    fn down(members: &[Member]) -> Option<Plan> {
        plan(members, &[], Vec3::NEG_Y, Vec3::ZERO)
    }

    #[test]
    fn separate_glass_gets_separate_groups_and_overlapping_glass_shares_one() {
        let apart = down(&[cube(0, [0.0, 1.0, 0.0], 0.5), cube(1, [5.0, 1.0, 0.0], 0.5)]).expect("groups");
        assert_eq!(apart.groups.len(), 2);
        // The second sits under the first: their light would otherwise be carried twice.
        let stacked = down(&[cube(0, [0.0, 3.0, 0.0], 0.5), cube(1, [0.4, 1.0, 0.0], 0.5)]).expect("groups");
        assert_eq!(stacked.groups.len(), 1);
        assert_eq!(stacked.members, [(1, 0), (0, 0)]);
    }

    #[test]
    fn every_corner_of_a_group_lies_inside_its_square_and_comes_back() {
        let travel = Vec3::new(0.4, -0.8, 0.3).normalize();
        let eye = Vec3::new(700.0, 20.0, -300.0);
        let centre = [702.0, 21.0, -297.0];
        let plan = plan(&[cube(0, centre, 0.5)], &[], travel, eye).expect("group");
        let group = &plan.groups[0];
        let (vp, inverse) = (
            Mat4::from_cols_array_2d(&group.view_proj),
            Mat4::from_cols_array_2d(&group.inverse),
        );
        for corner in 0..8 {
            let side = |bit: u32| if corner >> bit & 1 == 0 { -0.5 } else { 0.5 };
            let world = Vec3::from_array(centre) + Vec3::new(side(0), side(1), side(2));
            let clip = vp.transform_point3(world);
            assert!(clip.x.abs() < 1.0 && clip.y.abs() < 1.0, "{clip}");
            assert!((0.0..=1.0).contains(&clip.z), "{clip}");
            assert!(inverse.transform_point3(clip).distance(world) < 2e-3);
        }
        assert!((light_travel(&group.view_proj) - travel).length() < 1e-4);
        assert!((plan.to_light + travel).length() < 1e-6);
    }

    #[test]
    fn a_pane_above_the_glass_is_inside_the_depth_range() {
        let pane = Aabb3 {
            min: [-1.0, 9.0, -1.0],
            max: [1.0, 9.1, 1.0],
        };
        let plan = plan(&[cube(0, [0.0, 1.0, 0.0], 0.5)], &[pane], Vec3::NEG_Y, Vec3::ZERO).expect("group");
        let clip =
            Mat4::from_cols_array_2d(&plan.groups[0].view_proj).transform_point3(Vec3::new(0.0, 9.1, 0.0));
        assert!((0.0..=1.0).contains(&clip.z), "{clip}");
    }

    #[test]
    fn crowded_glass_merges_small_neighbours_and_keeps_the_nearest_groups() {
        // Six small pieces 1 m apart fit in fewer squares.
        let row: Vec<Member> = (0..6).map(|i| cube(i, [i as f32, 1.0, 0.0], 0.1)).collect();
        let merged = down(&row).expect("groups");
        assert!(merged.groups.len() <= MAX_GROUPS);
        assert_eq!(merged.members.len(), 6, "no piece loses its caustic");
        // Six far apart do not merge; the four nearest the eye keep theirs.
        let spread: Vec<Member> = (0..6)
            .map(|i| cube(i, [i as f32 * 50.0, 1.0, 0.0], 0.5))
            .collect();
        let kept = down(&spread).expect("groups");
        let casters: Vec<usize> = kept.members.iter().map(|&(caster, _)| caster).collect();
        assert_eq!(casters, [0, 1, 2, 3]);
    }

    #[test]
    fn oversized_glass_and_glass_outside_every_cascade_keep_the_straight_tint() {
        assert!(down(&[cube(0, [0.0, 0.0, 0.0], MAX_HALF_M * 1.1)]).is_none());
        let mut unseen = cube(0, [0.0, 0.0, 0.0], 0.5);
        unseen.cascades = 0;
        assert!(down(&[unseen]).is_none());
        assert!(down(&[]).is_none());
    }

    #[test]
    fn the_sphere_holds_every_group_with_its_reach() {
        let plan = down(&[cube(0, [0.0, 1.0, 0.0], 0.5), cube(1, [6.0, 1.0, 0.0], 0.25)]).expect("groups");
        let [x, y, z, r] = plan.sphere();
        for group in &plan.groups {
            assert!(group.radius > group.reach_m);
            assert!(group.centre.distance(Vec3::new(x, y, z)) + group.radius <= r + 1e-3);
        }
    }

    #[test]
    fn params_measure_the_cascade_in_metres() {
        let vp = super::super::ortho_light_vp([0.0, -1.0, 0.0], [3.0, 0.0, 2.0], 16.0, 100.0, 0);
        let plan = down(&[cube(0, [3.0, 1.0, 2.0], 0.5)]).expect("group");
        let params = params_of(&plan, 0, &vp, 2048, 1024);
        let [opaque_m, depth_per_m, opaque_edge, layer_m] = params.cascade;
        assert!((opaque_m - 32.0 / 2048.0).abs() < 1e-6);
        assert!((layer_m - 32.0 / 1024.0).abs() < 1e-6);
        assert_eq!(opaque_edge, 2048.0);
        // One metre down the light is `depth_per_m` further in the map.
        let m = Mat4::from_cols_array_2d(&vp);
        let step = m.transform_point3(Vec3::ZERO).z - m.transform_point3(Vec3::Y).z;
        assert!((step - depth_per_m).abs() < 1e-6);
        assert_eq!(params.group_info[0][2], 1.0);
        assert_eq!(params_of(&plan, 1, &vp, 2048, 1024).group_info[0][2], 0.0);
        // The light's reach around the glass is the region drawn, and it is not the whole layer.
        let [x, y, w, h] = landing_rect(&plan, 0, &vp, 1024).expect("region");
        assert!(x > 0 && y > 0 && w < 1024 && h < 1024);
        assert!(x < 512 && x + w > 512 && y < 512 && y + h > 512);
    }
}
