// SPDX-License-Identifier: MPL-2.0
//! Guide interpolation, opacity shadows and the shared strand OIT target.

use std::sync::Arc;

use bytemuck::{Pod, Zeroable};
use regia_core::glam::camera::rh::proj::directx::orthographic;
use regia_core::glam::{Mat4, Vec3};
use wgpu::util::DeviceExt as _;

use super::FrameScene;
use crate::hair::strands::{GroomBounds, SEGMENTS, STRANDS_DRAWN, StrandGroom, StrandLod, StrandPose};
use crate::oit::{ACCUM_FORMAT, REVEALAGE_FORMAT};
use crate::parallel_finish::pass_cuts::SegmentedEncoder as _;
use crate::{RenderDevice, RenderError, TrackedDevice};

const OPACITY_SIZE: u32 = 256;
const SHADER: &str = include_str!("../../shaders/hair-strands.wgsl");

pub(super) struct Instance {
    groom: Arc<StrandGroom>,
    /// The simulated guides read once for culling, LOD and upload; `None` draws the rest shape.
    pose: Option<Arc<StrandPose>>,
    model: Mat4,
    lod: StrandLod,
    bounds: GroomBounds,
}

impl Instance {
    pub(super) fn count(&self) -> u32 {
        self.lod.strands
    }
}

/// The original scene remains borrowed for the common card-only frame. At close range its
/// mesh slot becomes a fiber draw, and the intervening band uses the forward LOD dither.
pub(super) fn select<'a>(
    device: &RenderDevice,
    scene: &FrameScene<'a>,
    modes: &super::steps::modes::FrameModes,
) -> (Option<FrameScene<'a>>, Vec<Instance>) {
    let mut instances = Vec::new();
    if !STRANDS_DRAWN
        || device.capabilities.max_storage_buffers_per_shader_stage < 3
        || !scene.meshes.iter().any(|m| m.material.strands.is_some())
        || !device.adapter.get_downlevel_capabilities().flags.contains(
            wgpu::DownlevelFlags::COMPUTE_SHADERS
                | wgpu::DownlevelFlags::VERTEX_STORAGE
                | wgpu::DownlevelFlags::INDEPENDENT_BLEND,
        )
    {
        return (None, instances);
    }
    let _span = tracing::trace_span!("strand_lod").entered();
    let mut cards = scene.clone();
    cards.meshes.retain_mut(|mesh| {
        let Some(groom) = mesh.material.strands.as_ref() else {
            return true;
        };
        if super::is_shadow_lod_key(mesh.mesh_key) {
            return true;
        }
        let cap = device.capabilities.max_storage_buffer_binding_size;
        let output_size = u64::from(groom.strand_count()) * (SEGMENTS as u64 + 1) * 16;
        if output_size > cap || (groom.points.len() as u64) * 16 > cap {
            return true;
        }
        let model = Mat4::from_cols_array_2d(&mesh.model);
        let pose = groom.pose();
        let bounds = groom.bounds(pose.as_deref(), model);
        let GroomBounds { center, radius, .. } = bounds;
        if !center.is_finite()
            || !radius.is_finite()
            || !modes.frustum.intersects_sphere(center.to_array(), radius)
        {
            return true;
        }
        let w = (modes.unjittered_vp * center.extend(1.0)).w;
        let pixels = modes.internal_h as f32 * radius * modes.unjittered_proj.y_axis.y.abs() / w.max(0.001);
        let mut lod = StrandLod::from_pixels(pixels, groom.strand_count());
        if lod.strands == 0 {
            return true;
        }
        let existing = if mesh.lod_dither < 0.0 {
            1.0 + mesh.lod_dither
        } else if mesh.lod_dither > 0.0 {
            mesh.lod_dither
        } else {
            1.0
        };
        if existing <= 0.0 {
            return false;
        }
        lod.strand_coverage *= existing;
        instances.push(Instance {
            groom: groom.clone(),
            pose,
            model,
            lod,
            bounds,
        });
        if lod.card_coverage <= 0.0 {
            return false;
        }
        let keep = existing * lod.card_coverage;
        // Opposite sides of an existing mesh LOD fade occupy disjoint portions of the hash range.
        mesh.lod_dither = if mesh.lod_dither < 0.0 { keep - 1.0 } else { keep };
        true
    });
    (Some(cards), instances)
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct StrandParams {
    view_proj: [[f32; 4]; 4],
    model: [[f32; 4]; 4],
    light_proj: [[f32; 4]; 4],
    eye_scale: [f32; 4],
    sun_ambient: [f32; 4],
    light_exposure: [f32; 4],
    viewport: [f32; 4],
    distribution: [f32; 4],
    fiber: [f32; 4],
    tilt_variation: [f32; 4],
    root: [f32; 4],
    tip: [f32; 4],
    counts: [u32; 4],
}

pub(super) struct View<'a> {
    pub scene: &'a FrameScene<'a>,
    pub vp: Mat4,
    pub color: &'a wgpu::TextureView,
    pub depth: &'a wgpu::TextureView,
    pub viewport: [f32; 4],
    pub exposure: f32,
    pub hdr: bool,
    pub srgb: bool,
}

impl StrandParams {
    fn new(draw: &Instance, view: &View<'_>) -> Self {
        let groom = &draw.groom;
        let GroomBounds {
            center,
            radius,
            scale,
        } = draw.bounds;
        let light = view.scene.directional;
        let sun = (-Vec3::from(light.direction)).try_normalize().unwrap_or(Vec3::Y);
        let up = if sun.y.abs() > 0.9 { Vec3::X } else { Vec3::Y };
        let light_view = crate::view_math::look_at_view(center + sun * (2.0 * radius), center, up);
        let light_proj = orthographic(-radius, radius, -radius, radius, radius, 3.0 * radius) * light_view;
        let profile = groom.shading;
        let interp = groom.interpolation;
        Self {
            view_proj: view.vp.to_cols_array_2d(),
            model: draw.model.to_cols_array_2d(),
            light_proj: light_proj.to_cols_array_2d(),
            eye_scale: Vec3::from(view.scene.eye).extend(scale).to_array(),
            sun_ambient: sun.extend(view.scene.ambient_lux).to_array(),
            light_exposure: (Vec3::from(light.color) * light.illuminance)
                .extend(view.exposure)
                .to_array(),
            viewport: [
                view.viewport[2],
                view.viewport[3],
                OPACITY_SIZE as f32,
                if view.hdr {
                    1.0
                } else if view.srgb {
                    -1.0
                } else {
                    0.0
                },
            ],
            distribution: [
                interp.root_radius_m,
                interp.clumping,
                draw.lod.strand_coverage,
                1.0 / draw.lod.density.max(0.125),
            ],
            fiber: [
                profile.melanin,
                profile.red_melanin,
                profile.roughness,
                profile.azimuthal_roughness,
            ],
            tilt_variation: [profile.cuticle_tilt, profile.per_strand_variation, 0.0, 0.0],
            root: Vec3::from(profile.root_color).extend(0.0).to_array(),
            tip: Vec3::from(profile.tip_color).extend(0.0).to_array(),
            counts: [
                draw.lod.strands,
                groom.neighbors.len() as u32,
                interp.seed as u32,
                (interp.seed >> 32) as u32,
            ],
        }
    }
}

pub(crate) fn contract_rows() -> Vec<crate::ContractRow> {
    vec![crate::contract_row!(
        "hair-strands.wgsl",
        "StrandParams",
        StrandParams {
            view_proj,
            model,
            light_proj,
            eye_scale,
            sun_ambient,
            light_exposure,
            viewport,
            distribution,
            fiber,
            tilt_variation,
            root,
            tip,
            counts
        }
    )]
}

fn texture(
    d: &TrackedDevice,
    label: &str,
    width: u32,
    height: u32,
    format: wgpu::TextureFormat,
) -> wgpu::TextureView {
    d.create_texture(&wgpu::TextureDescriptor {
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
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    })
    .create_view(&Default::default())
}

fn pipe(
    d: &TrackedDevice,
    module: &wgpu::ShaderModule,
    vertex: &str,
    fragment: &str,
    targets: &[Option<wgpu::ColorTargetState>],
    depth: bool,
) -> wgpu::RenderPipeline {
    d.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(fragment),
        layout: None,
        vertex: wgpu::VertexState {
            module,
            entry_point: Some(vertex),
            buffers: &[],
            compilation_options: Default::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module,
            entry_point: Some(fragment),
            targets,
            compilation_options: Default::default(),
        }),
        primitive: wgpu::PrimitiveState {
            topology: if depth || vertex == "vs_light" {
                wgpu::PrimitiveTopology::TriangleStrip
            } else {
                wgpu::PrimitiveTopology::TriangleList
            },
            ..Default::default()
        },
        depth_stencil: depth.then_some(wgpu::DepthStencilState {
            format: wgpu::TextureFormat::Depth32Float,
            depth_write_enabled: Some(false),
            depth_compare: Some(wgpu::CompareFunction::LessEqual),
            stencil: Default::default(),
            bias: Default::default(),
        }),
        multisample: Default::default(),
        multiview_mask: None,
        cache: crate::pipeline_cache::cache_for(d).as_deref(),
    })
}

struct Pipelines {
    interpolate: wgpu::ComputePipeline,
    shadow: wgpu::RenderPipeline,
    shade: wgpu::RenderPipeline,
    resolve: wgpu::RenderPipeline,
}

impl Pipelines {
    fn new(d: &TrackedDevice, format: wgpu::TextureFormat) -> Result<Self, RenderError> {
        let source = crate::shader_lib::compose_source(SHADER, "hair-strands.wgsl", Default::default())?;
        let module = d.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("hair strands"),
            source: wgpu::ShaderSource::Naga(std::borrow::Cow::Owned(source)),
        });
        let interpolate = d.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("interpolate hair guides"),
            layout: None,
            module: &module,
            entry_point: Some("interpolate"),
            compilation_options: Default::default(),
            cache: crate::pipeline_cache::cache_for(d).as_deref(),
        });
        let add = wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::One,
            dst_factor: wgpu::BlendFactor::One,
            operation: wgpu::BlendOperation::Add,
        };
        let shadow = pipe(
            d,
            &module,
            "vs_light",
            "fs_light",
            &[Some(wgpu::ColorTargetState {
                format: ACCUM_FORMAT,
                blend: Some(wgpu::BlendState {
                    color: add,
                    alpha: add,
                }),
                write_mask: wgpu::ColorWrites::ALL,
            })],
            false,
        );
        let shade = pipe(
            d,
            &module,
            "vs_view",
            "fs_view",
            &crate::oit::accum_targets(),
            true,
        );
        let resolve = pipe(
            d,
            &module,
            "vs_full",
            "fs_resolve",
            &[Some(wgpu::ColorTargetState {
                format,
                blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                write_mask: wgpu::ColorWrites::COLOR,
            })],
            false,
        );
        Ok(Self {
            interpolate,
            shadow,
            shade,
            resolve,
        })
    }
}

fn bind(
    d: &TrackedDevice,
    layout: &wgpu::BindGroupLayout,
    entries: &[(u32, wgpu::BindingResource<'_>)],
) -> wgpu::BindGroup {
    let entries: Vec<_> = entries
        .iter()
        .map(|(binding, resource)| wgpu::BindGroupEntry {
            binding: *binding,
            resource: resource.clone(),
        })
        .collect();
    d.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("strand resources"),
        layout,
        entries: &entries,
    })
}

struct Resident {
    groom: Arc<StrandGroom>,
    guides: wgpu::Buffer,
    /// Serial of the pose in `guides`; 0 is the rest shape.
    pose: u64,
    params: wgpu::Buffer,
    opacity: wgpu::TextureView,
    generate: wgpu::BindGroup,
    shadow: wgpu::BindGroup,
    shade: wgpu::BindGroup,
}
impl Resident {
    fn new(d: &TrackedDevice, p: &Pipelines, g: &Arc<StrandGroom>) -> Self {
        let input = |label, data, usage| {
            d.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some(label),
                contents: data,
                usage: wgpu::BufferUsages::STORAGE | usage,
            })
        };
        let guides = input(
            "strand guides",
            bytemuck::cast_slice(&g.points),
            wgpu::BufferUsages::COPY_DST,
        );
        let neighbors = input(
            "strand guide neighbors",
            bytemuck::cast_slice(&g.neighbors),
            wgpu::BufferUsages::empty(),
        );
        let children = d.create_buffer(&wgpu::BufferDescriptor {
            label: Some("interpolated strands"),
            size: u64::from(g.strand_count()) * (SEGMENTS as u64 + 1) * 16,
            usage: wgpu::BufferUsages::STORAGE,
            mapped_at_creation: false,
        });
        let params = d.create_buffer(&wgpu::BufferDescriptor {
            label: Some("strand parameters"),
            size: std::mem::size_of::<StrandParams>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let opacity = texture(d, "strand opacity", OPACITY_SIZE, OPACITY_SIZE, ACCUM_FORMAT);
        let generate = bind(
            d,
            &p.interpolate.get_bind_group_layout(0),
            &[
                (0, params.as_entire_binding()),
                (1, guides.as_entire_binding()),
                (2, neighbors.as_entire_binding()),
                (3, children.as_entire_binding()),
            ],
        );
        let shadow = bind(
            d,
            &p.shadow.get_bind_group_layout(0),
            &[(0, params.as_entire_binding()), (4, children.as_entire_binding())],
        );
        let shade = bind(
            d,
            &p.shade.get_bind_group_layout(0),
            &[
                (0, params.as_entire_binding()),
                (4, children.as_entire_binding()),
                (5, wgpu::BindingResource::TextureView(&opacity)),
            ],
        );
        Self {
            groom: g.clone(),
            guides,
            pose: 0,
            params,
            opacity,
            generate,
            shadow,
            shade,
        }
    }
}

struct Targets {
    size: (u32, u32),
    accum: wgpu::TextureView,
    reveal: wgpu::TextureView,
    resolve: wgpu::BindGroup,
}

impl Targets {
    fn new(d: &TrackedDevice, p: &Pipelines, size: (u32, u32)) -> Self {
        let accum = texture(d, "strand weighted color", size.0, size.1, ACCUM_FORMAT);
        let reveal = texture(d, "strand revealage", size.0, size.1, REVEALAGE_FORMAT);
        let resolve = bind(
            d,
            &p.resolve.get_bind_group_layout(0),
            &[
                (6, wgpu::BindingResource::TextureView(&accum)),
                (7, wgpu::BindingResource::TextureView(&reveal)),
            ],
        );
        Self {
            size,
            accum,
            reveal,
            resolve,
        }
    }
}

fn attachment(
    view: &wgpu::TextureView,
    load: wgpu::LoadOp<wgpu::Color>,
) -> Option<wgpu::RenderPassColorAttachment<'_>> {
    Some(wgpu::RenderPassColorAttachment {
        view,
        depth_slice: None,
        resolve_target: None,
        ops: wgpu::Operations {
            load,
            store: wgpu::StoreOp::Store,
        },
    })
}

pub(super) struct StrandPass {
    format: wgpu::TextureFormat,
    pipes: Pipelines,
    instances: Vec<Resident>,
    targets: Option<Targets>,
}
impl StrandPass {
    pub(super) fn release_instances(&mut self) {
        self.instances.clear();
    }

    pub(super) fn for_view<'a>(
        slot: &'a mut Option<Self>,
        d: &TrackedDevice,
        format: wgpu::TextureFormat,
    ) -> Result<&'a mut Self, RenderError> {
        if slot.as_ref().is_none_or(|p| p.format != format) {
            *slot = Some(Self {
                format,
                pipes: Pipelines::new(d, format)?,
                instances: Vec::new(),
                targets: None,
            });
        }
        Ok(slot.as_mut().expect("strand pipelines created for this format"))
    }

    #[tracing::instrument(name="hair_strands",skip_all,fields(instances=draws.len()))]
    pub(super) fn record(
        &mut self,
        device: &RenderDevice,
        encoder: &mut wgpu::CommandEncoder,
        draws: &[Instance],
        view: View<'_>,
    ) {
        let d = &device.tracked();
        self.instances.truncate(draws.len());
        for (index, draw) in draws.iter().enumerate() {
            if self
                .instances
                .get(index)
                .is_none_or(|s| !Arc::ptr_eq(&s.groom, &draw.groom))
            {
                let resident = Resident::new(d, &self.pipes, &draw.groom);
                if let Some(slot) = self.instances.get_mut(index) {
                    *slot = resident;
                } else {
                    self.instances.push(resident);
                }
            }
            let g = &mut self.instances[index];
            let serial = draw.pose.as_ref().map_or(0, |p| p.serial);
            if g.pose != serial {
                let _span = tracing::trace_span!("strand_pose_upload").entered();
                let points = draw.pose.as_ref().map_or(&draw.groom.points, |p| &p.points);
                device
                    .queue
                    .write_buffer(&g.guides, 0, bytemuck::cast_slice(points));
                g.pose = serial;
            }
            device
                .queue
                .write_buffer(&g.params, 0, bytemuck::bytes_of(&StrandParams::new(draw, &view)));
            {
                let _span = tracing::trace_span!("strand_interpolation").entered();
                let mut pass = encoder.segmented_compute_pass(&wgpu::ComputePassDescriptor {
                    label: Some("interpolate hair guides"),
                    timestamp_writes: None,
                });
                pass.set_pipeline(&self.pipes.interpolate);
                pass.set_bind_group(0, &g.generate, &[]);
                pass.dispatch_workgroups(draw.lod.strands.div_ceil(64), 1, 1);
            }
            let _span = tracing::trace_span!("strand_opacity").entered();
            let mut pass = encoder.segmented_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("strand opacity shadow"),
                color_attachments: &[attachment(
                    &g.opacity,
                    wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                )],
                ..Default::default()
            });
            pass.set_pipeline(&self.pipes.shadow);
            pass.set_bind_group(0, &g.shadow, &[]);
            pass.draw(0..(SEGMENTS as u32 + 1) * 2, 0..draw.lod.strands);
        }
        let size = (view.depth.texture().width(), view.depth.texture().height());
        if self.targets.as_ref().is_none_or(|t| t.size != size) {
            self.targets = Some(Targets::new(d, &self.pipes, size));
        }
        let targets = self.targets.as_ref().expect("strand targets allocated");
        let [x, y, w, h] = view.viewport;
        {
            let _span = tracing::trace_span!("strand_shading").entered();
            let mut pass = encoder.segmented_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("strand weighted transparency"),
                color_attachments: &[
                    attachment(&targets.accum, wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)),
                    attachment(&targets.reveal, wgpu::LoadOp::Clear(wgpu::Color::WHITE)),
                ],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: view.depth,
                    depth_ops: None,
                    stencil_ops: None,
                }),
                ..Default::default()
            });
            pass.set_viewport(x, y, w, h, 0.0, 1.0);
            pass.set_pipeline(&self.pipes.shade);
            for (draw, g) in draws.iter().zip(&self.instances) {
                pass.set_bind_group(0, &g.shade, &[]);
                pass.draw(0..(SEGMENTS as u32 + 1) * 2, 0..draw.lod.strands);
            }
        }
        let mut pass = encoder.segmented_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("strand OIT composite"),
            color_attachments: &[attachment(view.color, wgpu::LoadOp::Load)],
            ..Default::default()
        });
        pass.set_viewport(x, y, w, h, 0.0, 1.0);
        pass.set_pipeline(&self.pipes.resolve);
        pass.set_bind_group(0, &targets.resolve, &[]);
        pass.draw(0..3, 0..1);
    }
}

impl super::FrameRenderer {
    /// Number of fibers drawn by the most recently encoded view.
    pub fn visible_hair_strands(&self) -> u64 {
        self.visible_hair_strands
    }
}
