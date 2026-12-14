// SPDX-License-Identifier: MPL-2.0
//! The GPU passes of moment-based order-independent transparency (ADR-10993) over screen-space
//! quads: the moments pass, the shading pass with its early-out counter, and the two-draw
//! composite, all in `shaders/oit_moments.wgsl`.
//!
//! [`render_quads`] draws a list of translucent quads in the order given and reads the image back.
//! It is the conformance harness of the passes: the tests hold it to the CPU sorted reference
//! ([`super::composite_sorted`]) and to itself across draw orders. The frame's forward variant
//! takes the same shader functions.

use super::{
    DepthWarp, MOMENTS_FORMAT, MomentFragment, OPTICAL_DEPTH_FORMAT, SHADE_FORMAT, moments_supported,
};
use wgpu::util::DeviceExt as _;

use crate::{RenderDevice, RenderError};

/// The image's format: 32-bit floats, so a readback holds what the passes computed.
const IMAGE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba32Float;

/// A translucent quad: a pixel rectangle covered by one fragment per pixel.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MomentQuad {
    /// `[x0, y0, x1, y1]` in pixels, y down.
    pub rect: [f32; 4],
    /// The fragment each covered pixel gets.
    pub fragment: MomentFragment,
}

/// What [`render_quads`] draws.
#[derive(Debug, Clone, PartialEq)]
pub struct MomentQuadScene {
    /// Image width in pixels, at least 1.
    pub width: u32,
    /// Image height in pixels, at least 1.
    pub height: u32,
    /// The opaque image behind every quad.
    pub background: [f32; 3],
    /// The depth warp of the moments.
    pub warp: DepthWarp,
    /// The quads, in draw order.
    pub quads: Vec<MomentQuad>,
    /// Skip shading fragments behind opaque layers ([`super::EARLY_OUT_TRANSMITTANCE`]).
    pub early_out: bool,
}

/// What [`render_quads`] read back.
#[derive(Debug, Clone, PartialEq)]
pub struct MomentQuadImage {
    /// Image width in pixels.
    pub width: u32,
    /// Image height in pixels.
    pub height: u32,
    /// Linear color, row by row from the top.
    pub pixels: Vec<[f32; 3]>,
    /// Fragments the early-out skipped.
    pub skipped: u32,
    /// Fragments the shading pass shaded.
    pub shaded: u32,
}

impl MomentQuadImage {
    /// The pixel at `(x, y)`.
    #[must_use]
    pub fn at(&self, x: u32, y: u32) -> [f32; 3] {
        self.pixels[(y * self.width + x) as usize]
    }
}

/// Uniform parameters of `shaders/oit_moments.wgsl::Params`.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Params {
    size: [f32; 4],
}

/// Shader layout contract row for `shaders/oit_moments.wgsl::Params` (ADR-3002, ADR-10993).
pub(crate) fn contract_rows() -> Vec<crate::ContractRow> {
    vec![crate::contract_row!(
        "oit_moments.wgsl",
        "Params",
        Params { size }
    )]
}

/// One instance of the quad vertex buffer: rect, color and alpha, tint and the additive flag, the
/// warped depth.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct QuadInstance {
    rect: [f32; 4],
    color: [f32; 4],
    tint: [f32; 4],
    depth: [f32; 4],
}

fn instance(quad: &MomentQuad, warp: DepthWarp) -> QuadInstance {
    let f = quad.fragment;
    QuadInstance {
        rect: quad.rect,
        color: [f.color[0], f.color[1], f.color[2], f.alpha],
        tint: [
            f.tint[0],
            f.tint[1],
            f.tint[2],
            if f.additive { 1.0 } else { 0.0 },
        ],
        depth: [warp.warp(f.distance), 0.0, 0.0, 0.0],
    }
}

fn texture_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: false },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    }
}

fn target(format: wgpu::TextureFormat, blend: wgpu::BlendState) -> Option<wgpu::ColorTargetState> {
    Some(wgpu::ColorTargetState {
        format,
        blend: Some(blend),
        write_mask: wgpu::ColorWrites::ALL,
    })
}

const ADD: wgpu::BlendState = wgpu::BlendState {
    color: wgpu::BlendComponent {
        src_factor: wgpu::BlendFactor::One,
        dst_factor: wgpu::BlendFactor::One,
        operation: wgpu::BlendOperation::Add,
    },
    alpha: wgpu::BlendComponent {
        src_factor: wgpu::BlendFactor::One,
        dst_factor: wgpu::BlendFactor::One,
        operation: wgpu::BlendOperation::Add,
    },
};

const MULTIPLY: wgpu::BlendState = wgpu::BlendState {
    color: wgpu::BlendComponent {
        src_factor: wgpu::BlendFactor::Zero,
        dst_factor: wgpu::BlendFactor::Src,
        operation: wgpu::BlendOperation::Add,
    },
    alpha: wgpu::BlendComponent {
        src_factor: wgpu::BlendFactor::Zero,
        dst_factor: wgpu::BlendFactor::One,
        operation: wgpu::BlendOperation::Add,
    },
};

struct Targets {
    moments: wgpu::Texture,
    optical: wgpu::Texture,
    light: wgpu::Texture,
    taken: wgpu::Texture,
    added: wgpu::Texture,
    image: wgpu::Texture,
}

fn targets(d: &wgpu::Device, width: u32, height: u32) -> Targets {
    let make = |label: &str, format: wgpu::TextureFormat, extra: wgpu::TextureUsages| {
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
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | extra,
            view_formats: &[],
        })
    };
    let bind = wgpu::TextureUsages::TEXTURE_BINDING;
    Targets {
        moments: make("oit moments", MOMENTS_FORMAT, bind),
        optical: make("oit optical depth", OPTICAL_DEPTH_FORMAT, bind),
        light: make("oit moments light", SHADE_FORMAT, bind),
        taken: make("oit moments taken", SHADE_FORMAT, bind),
        added: make("oit moments added", SHADE_FORMAT, bind),
        image: make("oit moments image", IMAGE_FORMAT, wgpu::TextureUsages::COPY_SRC),
    }
}

fn view(texture: &wgpu::Texture) -> wgpu::TextureView {
    texture.create_view(&wgpu::TextureViewDescriptor::default())
}

fn cleared(view: &wgpu::TextureView, clear: wgpu::Color) -> Option<wgpu::RenderPassColorAttachment<'_>> {
    Some(wgpu::RenderPassColorAttachment {
        view,
        depth_slice: None,
        resolve_target: None,
        ops: wgpu::Operations {
            load: wgpu::LoadOp::Clear(clear),
            store: wgpu::StoreOp::Store,
        },
    })
}

/// The pipelines of the moments passes over quads, built once per device.
pub struct MomentQuadRenderer {
    params_bgl: wgpu::BindGroupLayout,
    moments_bgl: wgpu::BindGroupLayout,
    shade_bgl: wgpu::BindGroupLayout,
    moments_pipeline: wgpu::RenderPipeline,
    shade_pipeline: wgpu::RenderPipeline,
    through_pipeline: wgpu::RenderPipeline,
    resolve_pipeline: wgpu::RenderPipeline,
}

impl MomentQuadRenderer {
    /// Builds the pipelines.
    ///
    /// # Errors
    ///
    /// [`RenderError::Shader`] when the device cannot run the passes: no 32-bit float blending
    /// ([`moments_supported`]) or no writable storage in fragment shaders (the early-out counter).
    pub fn new(device: &RenderDevice) -> Result<Self, RenderError> {
        if !moments_supported(device.device.features()) {
            return Err(RenderError::Shader(
                "oit moments: the device cannot blend 32-bit float targets (FLOAT32_BLENDABLE)".into(),
            ));
        }
        if !device
            .adapter
            .get_downlevel_capabilities()
            .flags
            .contains(wgpu::DownlevelFlags::FRAGMENT_WRITABLE_STORAGE)
        {
            return Err(RenderError::Shader(
                "oit moments: the device has no writable storage in fragment shaders".into(),
            ));
        }
        let d = &device.device;
        let module = d.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("oit moments"),
            source: wgpu::ShaderSource::Wgsl(include_str!("../../shaders/oit_moments.wgsl").into()),
        });

        let params_bgl = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("oit moments params"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let moments_bgl = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("oit moments read"),
            entries: &[
                texture_entry(0),
                texture_entry(1),
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: false },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        let shade_bgl = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("oit moments shade read"),
            entries: &[texture_entry(0), texture_entry(1), texture_entry(2)],
        });
        let layout = |label: &str, groups: &[Option<&wgpu::BindGroupLayout>]| {
            d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some(label),
                bind_group_layouts: groups,
                immediate_size: 0,
            })
        };
        let moments_layout = layout("oit moments pass 1", &[Some(&params_bgl)]);
        let shade_layout = layout("oit moments pass 2", &[Some(&params_bgl), Some(&moments_bgl)]);
        let composite_layout = layout(
            "oit moments composite",
            &[Some(&params_bgl), Some(&moments_bgl), Some(&shade_bgl)],
        );

        let instance_layout = wgpu::VertexBufferLayout {
            array_stride: std::mem::size_of::<QuadInstance>() as u64,
            step_mode: wgpu::VertexStepMode::Instance,
            attributes: &wgpu::vertex_attr_array![
                0 => Float32x4,
                1 => Float32x4,
                2 => Float32x4,
                3 => Float32x4
            ],
        };
        let quad_pipeline = |label: &str,
                             layout: &wgpu::PipelineLayout,
                             entry: &str,
                             targets: &[Option<wgpu::ColorTargetState>]| {
            d.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(label),
                layout: Some(layout),
                vertex: wgpu::VertexState {
                    module: &module,
                    entry_point: Some("vs_quad"),
                    buffers: &[Some(instance_layout.clone())],
                    compilation_options: Default::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: &module,
                    entry_point: Some(entry),
                    targets,
                    compilation_options: Default::default(),
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                multiview_mask: None,
                cache: None,
            })
        };
        let moments_pipeline = quad_pipeline(
            "oit moments pass 1",
            &moments_layout,
            "fs_moments",
            &[target(MOMENTS_FORMAT, ADD), target(OPTICAL_DEPTH_FORMAT, ADD)],
        );
        let shade_pipeline = quad_pipeline(
            "oit moments pass 2",
            &shade_layout,
            "fs_shade",
            &[
                target(SHADE_FORMAT, ADD),
                target(SHADE_FORMAT, ADD),
                target(SHADE_FORMAT, ADD),
            ],
        );
        let full_pipeline = |label: &str, entry: &str, blend: wgpu::BlendState| {
            d.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(label),
                layout: Some(&composite_layout),
                vertex: wgpu::VertexState {
                    module: &module,
                    entry_point: Some("vs_full"),
                    buffers: &[],
                    compilation_options: Default::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: &module,
                    entry_point: Some(entry),
                    targets: &[target(IMAGE_FORMAT, blend)],
                    compilation_options: Default::default(),
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                multiview_mask: None,
                cache: None,
            })
        };
        let through_pipeline = full_pipeline("oit moments through", "fs_through", MULTIPLY);
        let resolve_pipeline = full_pipeline("oit moments resolve", "fs_resolve", ADD);
        Ok(Self {
            params_bgl,
            moments_bgl,
            shade_bgl,
            moments_pipeline,
            shade_pipeline,
            through_pipeline,
            resolve_pipeline,
        })
    }

    /// Draws `scene`'s quads through the moments passes, in the order given, and reads the image
    /// and the early-out counters back.
    ///
    /// # Errors
    ///
    /// A poll failure or a failed readback.
    pub fn render(
        &self,
        device: &RenderDevice,
        scene: &MomentQuadScene,
    ) -> Result<MomentQuadImage, RenderError> {
        let _span = tracing::info_span!("oit_moments_quads").entered();
        let d = &device.device;
        let (width, height) = (scene.width.max(1), scene.height.max(1));
        let Self {
            params_bgl,
            moments_bgl,
            shade_bgl,
            moments_pipeline,
            shade_pipeline,
            through_pipeline,
            resolve_pipeline,
        } = self;
        let t = targets(d, width, height);
        let views = [&t.moments, &t.optical, &t.light, &t.taken, &t.added, &t.image].map(view);
        let [
            moments_view,
            optical_view,
            light_view,
            taken_view,
            added_view,
            image_view,
        ] = &views;

        let params_data = Params {
            size: [
                width as f32,
                height as f32,
                if scene.early_out { 1.0 } else { 0.0 },
                0.0,
            ],
        };
        let params = d.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("oit moments params"),
            contents: bytemuck::bytes_of(&params_data),
            usage: wgpu::BufferUsages::UNIFORM,
        });
        let instances: Vec<QuadInstance> = scene.quads.iter().map(|q| instance(q, scene.warp)).collect();
        let instance_buffer = d.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("oit moments quads"),
            contents: if instances.is_empty() {
                &[0u8; 64][..]
            } else {
                bytemuck::cast_slice(&instances)
            },
            usage: wgpu::BufferUsages::VERTEX,
        });
        let counters = d.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("oit moments counters"),
            contents: bytemuck::cast_slice(&[0u32; 4]),
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
        });
        let params_bg = d.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("oit moments params"),
            layout: params_bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: params.as_entire_binding(),
            }],
        });
        let moments_bg = d.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("oit moments read"),
            layout: moments_bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(moments_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(optical_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: counters.as_entire_binding(),
                },
            ],
        });
        let shade_bg = d.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("oit moments shade read"),
            layout: shade_bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(light_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(taken_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(added_view),
                },
            ],
        });

        let count = instances.len() as u32;
        let mut encoder = d.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("oit moments"),
        });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("oit moments pass 1"),
                color_attachments: &[
                    cleared(moments_view, wgpu::Color::TRANSPARENT),
                    cleared(optical_view, wgpu::Color::TRANSPARENT),
                ],
                ..Default::default()
            });
            pass.set_pipeline(moments_pipeline);
            pass.set_bind_group(0, &params_bg, &[]);
            pass.set_vertex_buffer(0, instance_buffer.slice(..));
            pass.draw(0..6, 0..count);
        }
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("oit moments pass 2"),
                color_attachments: &[
                    cleared(light_view, wgpu::Color::TRANSPARENT),
                    cleared(taken_view, wgpu::Color::TRANSPARENT),
                    cleared(added_view, wgpu::Color::TRANSPARENT),
                ],
                ..Default::default()
            });
            pass.set_pipeline(shade_pipeline);
            pass.set_bind_group(0, &params_bg, &[]);
            pass.set_bind_group(1, &moments_bg, &[]);
            pass.set_vertex_buffer(0, instance_buffer.slice(..));
            pass.draw(0..6, 0..count);
        }
        {
            let [r, g, b] = scene.background.map(f64::from);
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("oit moments composite"),
                color_attachments: &[cleared(image_view, wgpu::Color { r, g, b, a: 1.0 })],
                ..Default::default()
            });
            pass.set_bind_group(0, &params_bg, &[]);
            pass.set_bind_group(1, &moments_bg, &[]);
            pass.set_bind_group(2, &shade_bg, &[]);
            pass.set_pipeline(through_pipeline);
            pass.draw(0..3, 0..1);
            pass.set_pipeline(resolve_pipeline);
            pass.draw(0..3, 0..1);
        }
        let row =
            (width * 16).div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT) * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let image_size = u64::from(row) * u64::from(height);
        let image_staging = d.create_buffer(&wgpu::BufferDescriptor {
            label: Some("oit moments image readback"),
            size: image_size,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let counter_staging = d.create_buffer(&wgpu::BufferDescriptor {
            label: Some("oit moments counter readback"),
            size: 16,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        encoder.copy_texture_to_buffer(
            t.image.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &image_staging,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(row),
                    rows_per_image: Some(height),
                },
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        encoder.copy_buffer_to_buffer(&counters, 0, &counter_staging, 0, 16);
        device.queue.submit([encoder.finish()]);

        let image_bytes = read(device, &image_staging)?;
        let counter_bytes = read(device, &counter_staging)?;
        let floats: Vec<f32> = bytemuck::pod_collect_to_vec(&image_bytes);
        let words: Vec<u32> = bytemuck::pod_collect_to_vec(&counter_bytes);
        let stride = (row / 4) as usize;
        let mut pixels = Vec::with_capacity((width * height) as usize);
        for y in 0..height as usize {
            for x in 0..width as usize {
                let at = y * stride + x * 4;
                pixels.push([floats[at], floats[at + 1], floats[at + 2]]);
            }
        }
        Ok(MomentQuadImage {
            width,
            height,
            pixels,
            skipped: words.first().copied().unwrap_or(0),
            shaded: words.get(1).copied().unwrap_or(0),
        })
    }
}

/// Draws `scene` with a [`MomentQuadRenderer`] built for the call.
///
/// # Errors
///
/// See [`MomentQuadRenderer::new`] and [`MomentQuadRenderer::render`].
pub fn render_quads(device: &RenderDevice, scene: &MomentQuadScene) -> Result<MomentQuadImage, RenderError> {
    MomentQuadRenderer::new(device)?.render(device, scene)
}

/// Maps `staging` after the submission and copies its bytes out.
fn read(device: &RenderDevice, staging: &wgpu::Buffer) -> Result<Vec<u8>, RenderError> {
    let (tx, rx) = std::sync::mpsc::channel();
    staging.slice(..).map_async(wgpu::MapMode::Read, move |r| {
        let _ = tx.send(r);
    });
    device
        .tracked()
        .poll(wgpu::PollType::wait_indefinitely())
        .map_err(RenderError::Poll)?;
    rx.recv()
        .map_err(|_| RenderError::Readback("map callback dropped".into()))?
        .map_err(|e| RenderError::Readback(e.to_string()))?;
    let bytes = staging
        .slice(..)
        .get_mapped_range()
        .map_err(|e| RenderError::Readback(e.to_string()))?
        .to_vec();
    staging.unmap();
    Ok(bytes)
}
