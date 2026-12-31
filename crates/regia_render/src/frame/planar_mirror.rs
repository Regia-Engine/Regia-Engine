// SPDX-License-Identifier: MPL-2.0
//! Planar mirror composite (ADR-15274). After screen-space reflections, pixels of a mirror that
//! lie on a drawn reflector are replaced with that reflector's image. The image is display-referred;
//! the same mid-grey inverse used by water puts it back into the pre-exposed HDR target. A frame
//! with no matching reflector leaves every pixel as it was.

use crate::frame_work::counted::*;
use crate::{RenderError, TrackedDevice};

use super::FrameRenderer;
use super::planar_reflection::DrawnPlanarReflection;

/// Plane distance (m) inside which a reconstructed pixel belongs to a reflector.
const PLANE_EPSILON_M: f32 = 0.08;

/// 256 bytes: three `mat4`s and four `vec4`s, matching `planar_mirror.wgsl`.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct MirrorParams {
    clip0: [[f32; 4]; 4],
    clip1: [[f32; 4]; 4],
    inv_view_proj: [[f32; 4]; 4],
    plane0: [f32; 4],
    plane1: [f32; 4],
    /// `x` roughness blur, `y` inverse-tonemap scale, `z` debug code, `w` plane epsilon.
    misc0: [f32; 4],
    /// `x` roughness blur of the second reflector, `y` 1 when it is bound.
    misc1: [f32; 4],
}

const _: () = assert!(std::mem::size_of::<MirrorParams>() == 256);

/// Rust/WGSL agreement row for the planar mirror composite's parameter block.
pub(crate) fn contract_rows() -> Vec<crate::ContractRow> {
    vec![crate::contract_row!(
        "planar_mirror.wgsl",
        "MirrorParams",
        MirrorParams {
            clip0,
            clip1,
            inv_view_proj,
            plane0,
            plane1,
            misc0,
            misc1,
        }
    )]
}

struct Pipe {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    format: wgpu::TextureFormat,
}

struct Target {
    view: wgpu::TextureView,
    size: (u32, u32),
    format: wgpu::TextureFormat,
}

type MirrorBgKey = (
    wgpu::Buffer,
    wgpu::TextureView,
    wgpu::TextureView,
    wgpu::TextureView,
    wgpu::TextureView,
);

/// The composite's GPU state. Built on the first frame that has a reflector to draw.
#[derive(Default)]
pub(super) struct Pass {
    pipe: Option<Pipe>,
    params: Option<wgpu::Buffer>,
    param_bytes: Vec<u8>,
    sampler: Option<wgpu::Sampler>,
    /// 1×1 black stand-in for the second planar texture when only one reflector is bound.
    dummy: Option<wgpu::TextureView>,
    dummy_cleared: bool,
    target: Option<Target>,
    groups: crate::bind_cache::BindCache<MirrorBgKey>,
    /// [`PlanarReflectionDebug::as_code`]: 0 off, 1 texture, 2 corner.
    debug: u8,
}

impl FrameRenderer {
    /// Stores the planar-reflection debug mode the next mirror composite reads.
    ///
    /// `0` composites real mirrors, `1` writes the reflection colour on the plane, and `2` also
    /// blits the first reflection into the top-left quarter. Any other value is off.
    /// [`crate::PlanarReflectionDebug::as_code`] produces these values.
    pub fn set_planar_reflection_debug(&mut self, mode: u8) {
        self.planar_mirror.debug = mode;
    }

    /// Copies the HDR image and replaces mirror pixels that lie on a drawn reflector.
    ///
    /// `reflections` is the first two images drawn for this camera, in draw order. An empty list
    /// returns `hdr` unchanged. The output is a new target: the HDR image cannot be read and
    /// written in one pass.
    #[allow(clippy::too_many_arguments)] // one composite's whole frame input
    pub(super) fn record_planar_mirror(
        &mut self,
        d: &TrackedDevice,
        encoder: &mut wgpu::CommandEncoder,
        hdr: &wgpu::TextureView,
        depth: &wgpu::TextureView,
        width: u32,
        height: u32,
        format: wgpu::TextureFormat,
        inv_view_proj: [[f32; 4]; 4],
        reflections: &[(wgpu::TextureView, DrawnPlanarReflection)],
        pre_exposure: f32,
    ) -> Result<wgpu::TextureView, RenderError> {
        let _span = tracing::info_span!("planar_mirror").entered();
        let _crumb = crate::breadcrumbs::frame_pass("planar_mirror");
        if reflections.is_empty() {
            return Ok(hdr.clone());
        }
        self.planar_mirror.record(
            d,
            &mut self.belt,
            encoder,
            hdr,
            depth,
            width,
            height,
            format,
            inv_view_proj,
            reflections,
            pre_exposure,
        )
    }
}

impl Pass {
    #[allow(clippy::too_many_arguments)] // one composite's whole frame input
    fn record(
        &mut self,
        d: &TrackedDevice,
        belt: &mut crate::staging::StagingBelt,
        encoder: &mut wgpu::CommandEncoder,
        hdr: &wgpu::TextureView,
        depth: &wgpu::TextureView,
        width: u32,
        height: u32,
        format: wgpu::TextureFormat,
        inv_view_proj: [[f32; 4]; 4],
        reflections: &[(wgpu::TextureView, DrawnPlanarReflection)],
        pre_exposure: f32,
    ) -> Result<wgpu::TextureView, RenderError> {
        self.ensure(d, format)?;
        self.ensure_target(d, width, height, format);
        self.clear_dummy(encoder);
        let (view0, drawn0) = &reflections[0];
        let second = reflections.get(1);
        let params = MirrorParams {
            clip0: drawn0.clip_from_world,
            clip1: second
                .map(|(_, drawn)| drawn.clip_from_world)
                .unwrap_or(identity_cols()),
            inv_view_proj,
            plane0: drawn0.plane,
            plane1: second
                .map(|(_, drawn)| drawn.plane)
                .unwrap_or([0.0, 1.0, 0.0, 1.0e8]),
            misc0: [
                drawn0.roughness_blur,
                inverse_scale(pre_exposure),
                self.debug as f32,
                PLANE_EPSILON_M,
            ],
            misc1: [
                second.map(|(_, drawn)| drawn.roughness_blur).unwrap_or(0.0),
                if second.is_some() { 1.0 } else { 0.0 },
                0.0,
                0.0,
            ],
        };
        let Some(params_buf) = self.params.clone() else {
            return Err(RenderError::Shader("planar mirror: no params buffer".into()));
        };
        belt.write_if_changed(
            d,
            encoder,
            &params_buf,
            bytemuck::bytes_of(&params),
            &mut self.param_bytes,
        );
        let Some(layout) = self.pipe.as_ref().map(|pipe| pipe.layout.clone()) else {
            return Err(RenderError::Shader("planar mirror: no pipeline".into()));
        };
        let Some(pipeline) = self.pipe.as_ref().map(|pipe| pipe.pipeline.clone()) else {
            return Err(RenderError::Shader("planar mirror: no pipeline".into()));
        };
        let Some(sampler) = self.sampler.clone() else {
            return Err(RenderError::Shader("planar mirror: no sampler".into()));
        };
        let Some(dummy) = self.dummy.clone() else {
            return Err(RenderError::Shader("planar mirror: no stand-in".into()));
        };
        let view1 = second.map(|(view, _)| view).unwrap_or(&dummy);
        let key = (
            params_buf.clone(),
            hdr.clone(),
            depth.clone(),
            view0.clone(),
            view1.clone(),
        );
        let group = self.groups.get_or_insert_with(key, || {
            d.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("planar mirror"),
                layout: &layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: params_buf.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(hdr),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::TextureView(depth),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: wgpu::BindingResource::TextureView(view0),
                    },
                    wgpu::BindGroupEntry {
                        binding: 4,
                        resource: wgpu::BindingResource::TextureView(view1),
                    },
                    wgpu::BindGroupEntry {
                        binding: 5,
                        resource: wgpu::BindingResource::Sampler(&sampler),
                    },
                ],
            })
        });
        let Some(out) = self.target.as_ref().map(|target| target.view.clone()) else {
            return Err(RenderError::Shader("planar mirror: no target".into()));
        };
        let mut pass = encoder.counted_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("planar mirror"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &out,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        pass.counted_set_pipeline(&pipeline);
        pass.counted_set_bind_group(0, &group, &[]);
        pass.counted_draw(0..3, 0..1);
        drop(pass);
        Ok(out)
    }

    fn ensure(&mut self, d: &TrackedDevice, format: wgpu::TextureFormat) -> Result<(), RenderError> {
        if self.sampler.is_none() {
            self.sampler = Some(d.create_sampler(&wgpu::SamplerDescriptor {
                label: Some("planar mirror"),
                address_mode_u: wgpu::AddressMode::ClampToEdge,
                address_mode_v: wgpu::AddressMode::ClampToEdge,
                mag_filter: wgpu::FilterMode::Linear,
                min_filter: wgpu::FilterMode::Linear,
                ..Default::default()
            }));
        }
        if self.dummy.is_none() {
            let texture = d.create_texture(&wgpu::TextureDescriptor {
                label: Some("planar mirror stand-in"),
                size: wgpu::Extent3d {
                    width: 1,
                    height: 1,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8UnormSrgb,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            });
            self.dummy = Some(texture.create_view(&wgpu::TextureViewDescriptor::default()));
            self.dummy_cleared = false;
        }
        if self.params.is_none() {
            self.params = Some(d.create_buffer(&wgpu::BufferDescriptor {
                label: Some("planar mirror params"),
                size: std::mem::size_of::<MirrorParams>() as u64,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }));
        }
        if self.pipe.as_ref().is_some_and(|pipe| pipe.format == format) {
            return Ok(());
        }
        let layout = match self.pipe.as_ref().map(|pipe| pipe.layout.clone()) {
            Some(layout) => layout,
            None => bind_layout(d),
        };
        let module = shader_module(d)?;
        let pipeline_layout = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("planar mirror"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = d.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("planar mirror"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: crate::pipeline_cache::cache_for(d).as_deref(),
        });
        self.pipe = Some(Pipe {
            pipeline,
            layout,
            format,
        });
        Ok(())
    }

    fn ensure_target(&mut self, d: &wgpu::Device, width: u32, height: u32, format: wgpu::TextureFormat) {
        let size = (width.max(1), height.max(1));
        if self
            .target
            .as_ref()
            .is_some_and(|target| target.size == size && target.format == format)
        {
            return;
        }
        let texture = d.create_texture(&wgpu::TextureDescriptor {
            label: Some("planar mirror color"),
            size: wgpu::Extent3d {
                width: size.0,
                height: size.1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        self.target = Some(Target {
            view: texture.create_view(&wgpu::TextureViewDescriptor::default()),
            size,
            format,
        });
    }

    fn clear_dummy(&mut self, encoder: &mut wgpu::CommandEncoder) {
        if self.dummy_cleared {
            return;
        }
        let Some(view) = self.dummy.clone() else {
            return;
        };
        let _pass = encoder.counted_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("planar mirror stand-in clear"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        drop(_pass);
        self.dummy_cleared = true;
    }
}

fn bind_layout(d: &TrackedDevice) -> wgpu::BindGroupLayout {
    let fragment = wgpu::ShaderStages::FRAGMENT;
    let uniform = wgpu::BindGroupLayoutEntry {
        binding: 0,
        visibility: fragment,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    };
    let unfiltered = |binding| wgpu::BindGroupLayoutEntry {
        binding,
        visibility: fragment,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: false },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    };
    let depth_binding = |binding| wgpu::BindGroupLayoutEntry {
        binding,
        visibility: fragment,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Depth,
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    };
    let filtered = |binding| wgpu::BindGroupLayoutEntry {
        binding,
        visibility: fragment,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    };
    d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("planar mirror"),
        entries: &[
            uniform,
            unfiltered(1),
            depth_binding(2),
            filtered(3),
            filtered(4),
            wgpu::BindGroupLayoutEntry {
                binding: 5,
                visibility: fragment,
                ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                count: None,
            },
        ],
    })
}

fn shader_module(d: &TrackedDevice) -> Result<wgpu::ShaderModule, RenderError> {
    let module = crate::shader_lib::compose_source(
        include_str!("../../shaders/planar_mirror.wgsl"),
        "planar_mirror.wgsl",
        std::collections::HashMap::new(),
    )?;
    Ok(d.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("planar_mirror.wgsl"),
        source: wgpu::ShaderSource::Naga(std::borrow::Cow::Owned(module)),
    }))
}

/// Column-major identity, used when the second reflector is absent.
fn identity_cols() -> [[f32; 4]; 4] {
    [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    ]
}

/// `k` such that `k · v / (1 − v)` returns 0.18 at the AgX mid grey of the sRGB reflection.
fn mid_grey_factor() -> f32 {
    let display = crate::tonemap::tonemap_agx([0.18; 3])[1];
    let linear = regia_core::math::srgb_to_linear(display);
    if linear > 0.0 && linear < 1.0 {
        0.18 * (1.0 - linear) / linear
    } else {
        1.0
    }
}

/// Scale written into the composite: `k` times the frame's pre-exposure, or `k` when that
/// exposure is zero or not finite.
fn inverse_scale(pre_exposure: f32) -> f32 {
    let k = mid_grey_factor();
    if pre_exposure.is_finite() && pre_exposure != 0.0 {
        k * pre_exposure
    } else {
        k
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_inverse_tonemap_scale_is_finite_and_keeps_a_zero_exposure() {
        let k = mid_grey_factor();
        assert!(k.is_finite() && k > 0.0);
        assert!((inverse_scale(1.0) - k).abs() < 1.0e-6);
        assert!((inverse_scale(0.0) - k).abs() < 1.0e-6);
        assert!((inverse_scale(f32::NAN) - k).abs() < 1.0e-6);
    }
}
