// SPDX-License-Identifier: MPL-2.0
//! GPU light pass: normal target, additive light quads, multiply composite.
//!
//! Sprite color is drawn into a same-format render target first (a texture cannot be sampled and
//! written in one pass). The composite writes the product into the target the unlit path would
//! have drawn, and the existing blit is unchanged. `Rgba16Float` holds values above 1 when the
//! device can blend it; otherwise the accumulation is stored at half scale in `Rgba8Unorm` and
//! the composite multiplies by 2.

use std::collections::HashMap;
use std::ops::Range;

use regia_core::math::UVec2;
use regia_render::RenderDevice;

use crate::batch::SpriteInstance;
use crate::light::GpuLight;
use crate::light_shadow::{GpuShadowSegment, SHADOW_RES, shadow_format_for_adapter};

const LIGHT_SHADER: &str = include_str!("../shaders/sprite2d_light.wgsl");
const SHADOW_SHADER: &str = include_str!("../shaders/sprite2d_shadow.wgsl");

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct CompositeUniform {
    bands: f32,
    scale: f32,
    _pad0: f32,
    _pad1: f32,
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct ShadowUniform {
    row_count: f32,
    shadow_res: f32,
    _pad0: f32,
    _pad1: f32,
}

/// The Rust side of each struct the light and shadow shaders bind.
pub(crate) fn contract_rows() -> Vec<regia_render::ContractRow> {
    use regia_render::{ContractRow, contract_row};
    vec![
        // The view buffer holds one matrix, written as column floats.
        ContractRow::new(
            "sprite2d_light.wgsl",
            "View",
            std::mem::size_of::<[f32; 16]>(),
            vec![("clip_from_world", 0)],
        ),
        contract_row!(
            "sprite2d_light.wgsl",
            "CompositeParams",
            CompositeUniform {
                bands,
                scale,
                _pad0,
                _pad1
            }
        ),
        contract_row!(
            "sprite2d_shadow.wgsl",
            "ShadowParams",
            ShadowUniform {
                row_count,
                shadow_res,
                _pad0,
                _pad1
            }
        ),
    ]
}

struct ScreenTarget {
    _texture: wgpu::Texture,
    view: wgpu::TextureView,
    size: UVec2,
    format: wgpu::TextureFormat,
}

/// Pipelines and targets for one device. Created the first time a frame has a visible light.
pub(crate) struct LightGpu {
    shader: wgpu::ShaderModule,
    load_layout: wgpu::BindGroupLayout,
    composite_layout: wgpu::BindGroupLayout,
    composite_pipeline_layout: wgpu::PipelineLayout,
    flat: wgpu::RenderPipeline,
    mapped: wgpu::RenderPipeline,
    shadow: wgpu::RenderPipeline,
    light: wgpu::RenderPipeline,
    /// By output format, and whether the pipeline blends over the output.
    composite: HashMap<(wgpu::TextureFormat, bool), wgpu::RenderPipeline>,
    color: Option<ScreenTarget>,
    normal: Option<ScreenTarget>,
    accum: Option<ScreenTarget>,
    shadow_color: Option<ScreenTarget>,
    shadow_depth: Option<ScreenTarget>,
    shadow_dummy: ScreenTarget,
    shadow_format: wgpu::TextureFormat,
    accum_format: wgpu::TextureFormat,
    store_scale: f32,
    reconstruct: f32,
    layer_buffer: Option<wgpu::Buffer>,
    shadow_segment_buffer: Option<wgpu::Buffer>,
    shadow_params_buffer: wgpu::Buffer,
    shadow_params_bind: wgpu::BindGroup,
    light_buffer: Option<wgpu::Buffer>,
    params_buffer: wgpu::Buffer,
    normal_bind: Option<wgpu::BindGroup>,
    load_key: Option<(u32, u32, u32)>,
    composite_bind: Option<wgpu::BindGroup>,
    composite_key: Option<(u32, u32, wgpu::TextureFormat)>,
}

/// Inputs of one lit frame. Grouped so the pass methods stay under the argument limit.
pub(crate) struct ShadeInput<'a> {
    /// Target the unlit path would have drawn into.
    pub dest: &'a wgpu::TextureView,
    /// Format of `dest`.
    pub dest_format: wgpu::TextureFormat,
    /// Blend the lit sprites over what `dest` holds instead of replacing it.
    pub blend_over: bool,
    /// Target size in pixels.
    pub size: UVec2,
    /// Sort layer of each sprite instance.
    pub layers: &'a [u32],
    /// Runs of instances that share one sprite texture and sampler, with its bind group. The normal
    /// pass skips the texels the sprite pass skips.
    pub color_batches: &'a [(wgpu::BindGroup, Range<u32>)],
    /// Runs of instances that share one normal image.
    pub normal_batches: &'a [(Option<u32>, Range<u32>)],
    /// Nearest unorm bind group per normal image.
    pub normal_binds: &'a [Option<wgpu::BindGroup>],
    /// Lights that survived the cap.
    pub lights: &'a [GpuLight],
    /// Projected occluder segments for the frame's shadowed lights.
    pub shadow_segments: &'a [GpuShadowSegment],
    /// Number of polar shadow rows used by `lights` (`0` skips the shadow pass).
    pub shadow_rows: u32,
    /// Ambient RGB cleared into the accumulation target.
    pub ambient: [f32; 3],
    /// Posterize steps. Below 2 the composite stays continuous.
    pub bands: u32,
    /// Sprite instance buffer.
    pub instances: Option<&'a wgpu::Buffer>,
    /// Used bytes of `instances`.
    pub instance_bytes: u64,
    /// Sprite view bind group.
    pub view_bind: &'a wgpu::BindGroup,
}

impl LightGpu {
    /// Builds the light pipelines. `view_layout` and `texture_layout` are the sprite pass layouts,
    /// so the sprite view bind group and the nearest unorm texture groups can be reused.
    pub(crate) fn new(
        device: &RenderDevice,
        view_layout: &wgpu::BindGroupLayout,
        texture_layout: &wgpu::BindGroupLayout,
    ) -> Self {
        let shadow_format = shadow_format_for_adapter(&device.adapter);
        let d = &device.device;
        let (accum_format, store_scale, reconstruct) = accum_choice(&device.adapter);
        let load_layout = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("sprite2d light load"),
            entries: &[texture_entry(0), texture_entry(1)],
        });
        let shader = d.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("sprite2d_light.wgsl"),
            source: wgpu::ShaderSource::Wgsl(LIGHT_SHADER.into()),
        });
        let shadow_shader = d.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("sprite2d_shadow.wgsl"),
            source: wgpu::ShaderSource::Wgsl(SHADOW_SHADER.into()),
        });
        let shadow_params_layout = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("sprite2d shadow params"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: wgpu::BufferSize::new(16),
                },
                count: None,
            }],
        });
        let shadow_pipeline_layout = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("sprite2d shadow rows"),
            bind_group_layouts: &[Some(&shadow_params_layout)],
            immediate_size: 0,
        });
        let flat_layout = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("sprite2d normal flat"),
            bind_group_layouts: &[Some(view_layout), Some(texture_layout)],
            immediate_size: 0,
        });
        let mapped_layout = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("sprite2d normal map"),
            bind_group_layouts: &[Some(view_layout), Some(texture_layout), Some(texture_layout)],
            immediate_size: 0,
        });
        let light_layout = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("sprite2d lights"),
            bind_group_layouts: &[Some(view_layout), None, Some(&load_layout)],
            immediate_size: 0,
        });
        let composite_layout = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("sprite2d light composite"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: wgpu::BufferSize::new(16),
                    },
                    count: None,
                },
                texture_entry(1),
                texture_entry(2),
            ],
        });
        let composite_pipeline_layout = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("sprite2d light composite"),
            bind_group_layouts: &[None, None, None, Some(&composite_layout)],
            immediate_size: 0,
        });
        let sprite_attrs = wgpu::vertex_attr_array![
            0 => Float32x2, 1 => Float32x2, 2 => Float32x2, 3 => Float32x2, 4 => Float32x2,
            5 => Float32x4, 6 => Uint32
        ];
        let layer_attrs = wgpu::vertex_attr_array![7 => Uint32];
        let normal_buffers = [
            Some(wgpu::VertexBufferLayout {
                array_stride: std::mem::size_of::<SpriteInstance>() as u64,
                step_mode: wgpu::VertexStepMode::Instance,
                attributes: &sprite_attrs,
            }),
            Some(wgpu::VertexBufferLayout {
                array_stride: 4,
                step_mode: wgpu::VertexStepMode::Instance,
                attributes: &layer_attrs,
            }),
        ];
        let segment_attrs = wgpu::vertex_attr_array![
            0 => Float32x2, 1 => Float32x2, 2 => Float32x2, 3 => Float32, 4 => Uint32
        ];
        let segment_buffers = [Some(wgpu::VertexBufferLayout {
            array_stride: std::mem::size_of::<GpuShadowSegment>() as u64,
            step_mode: wgpu::VertexStepMode::Instance,
            attributes: &segment_attrs,
        })];
        let light_attrs = wgpu::vertex_attr_array![
            0 => Float32x2, 1 => Float32, 2 => Float32, 3 => Float32x3, 4 => Float32,
            5 => Float32x2, 6 => Float32, 7 => Float32, 8 => Float32, 9 => Uint32, 10 => Uint32,
            11 => Uint32
        ];
        let light_buffers = [Some(wgpu::VertexBufferLayout {
            array_stride: std::mem::size_of::<GpuLight>() as u64,
            step_mode: wgpu::VertexStepMode::Instance,
            attributes: &light_attrs,
        })];
        let constants = [("store_scale", f64::from(store_scale))];
        let normal_target = [Some(color_target(wgpu::TextureFormat::Rgba8Unorm, None))];
        let flat = pipeline(
            d,
            &shader,
            &flat_layout,
            PipelineDesc {
                label: "sprite2d normal flat",
                vs: "vs_normal",
                fs: "fs_normal_flat",
                buffers: &normal_buffers,
                targets: &normal_target,
                constants: &[],
                depth_stencil: None,
            },
        );
        let mapped = pipeline(
            d,
            &shader,
            &mapped_layout,
            PipelineDesc {
                label: "sprite2d normal map",
                vs: "vs_normal",
                fs: "fs_normal_map",
                buffers: &normal_buffers,
                targets: &normal_target,
                constants: &[],
                depth_stencil: None,
            },
        );
        let shadow_target = [Some(color_target(shadow_format, None))];
        let shadow_depth_state = wgpu::DepthStencilState {
            format: wgpu::TextureFormat::Depth32Float,
            depth_write_enabled: Some(true),
            depth_compare: Some(wgpu::CompareFunction::Less),
            stencil: wgpu::StencilState::default(),
            bias: wgpu::DepthBiasState::default(),
        };
        let shadow = pipeline(
            d,
            &shadow_shader,
            &shadow_pipeline_layout,
            PipelineDesc {
                label: "sprite2d shadow rows",
                vs: "vs_shadow",
                fs: "fs_shadow",
                buffers: &segment_buffers,
                targets: &shadow_target,
                constants: &[],
                depth_stencil: Some(shadow_depth_state),
            },
        );
        let light_target = [Some(color_target(accum_format, Some(additive_blend())))];
        let light = pipeline(
            d,
            &shader,
            &light_layout,
            PipelineDesc {
                label: "sprite2d lights",
                vs: "vs_light",
                fs: "fs_light",
                buffers: &light_buffers,
                targets: &light_target,
                constants: &constants,
                depth_stencil: None,
            },
        );
        let shadow_params_buffer = d.create_buffer(&wgpu::BufferDescriptor {
            label: Some("sprite2d shadow params"),
            size: 16,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let shadow_params_bind = d.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("sprite2d shadow params"),
            layout: &shadow_params_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: shadow_params_buffer.as_entire_binding(),
            }],
        });
        let shadow_dummy = ensure_target(
            d,
            None,
            UVec2::ONE,
            shadow_format,
            wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            "sprite2d shadow dummy",
        );
        let params_buffer = d.create_buffer(&wgpu::BufferDescriptor {
            label: Some("sprite2d light composite params"),
            size: 16,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Self {
            shader,
            load_layout,
            composite_layout,
            composite_pipeline_layout,
            flat,
            mapped,
            shadow,
            light,
            composite: HashMap::new(),
            color: None,
            normal: None,
            accum: None,
            shadow_color: None,
            shadow_depth: None,
            shadow_dummy,
            shadow_format,
            accum_format,
            store_scale,
            reconstruct,
            layer_buffer: None,
            shadow_segment_buffer: None,
            shadow_params_buffer,
            shadow_params_bind,
            light_buffer: None,
            params_buffer,
            normal_bind: None,
            load_key: None,
            composite_bind: None,
            composite_key: None,
        }
    }

    /// Same-format color target the sprite pass draws into. The view is a clone; the texture stays here.
    pub(crate) fn color_target(
        &mut self,
        device: &wgpu::Device,
        size: UVec2,
        format: wgpu::TextureFormat,
    ) -> wgpu::TextureView {
        self.color = Some(ensure_target(
            device,
            self.color.take(),
            size,
            format,
            wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            "sprite2d light color",
        ));
        self.color
            .as_ref()
            .map(|target| target.view.clone())
            .unwrap_or_else(|| {
                // `ensure_target` just stored the view. A missing target is a bug in that helper.
                device
                    .create_texture(&wgpu::TextureDescriptor {
                        label: Some("sprite2d light color"),
                        size: wgpu::Extent3d {
                            width: 1,
                            height: 1,
                            depth_or_array_layers: 1,
                        },
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: wgpu::TextureDimension::D2,
                        format,
                        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
                        view_formats: &[],
                    })
                    .create_view(&wgpu::TextureViewDescriptor::default())
            })
    }

    /// Normal pass, polar shadow rows, additive lights, then the multiply into `dest`.
    pub(crate) fn shade(
        &mut self,
        device: &RenderDevice,
        encoder: &mut wgpu::CommandEncoder,
        input: &ShadeInput<'_>,
    ) {
        let _lights = tracing::info_span!("sprite2d.lights").entered();
        let d = &device.device;
        let size = input.size;
        let rt_sample = wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING;
        self.normal = Some(ensure_target(
            d,
            self.normal.take(),
            size,
            wgpu::TextureFormat::Rgba8Unorm,
            rt_sample,
            "sprite2d normals",
        ));
        self.accum = Some(ensure_target(
            d,
            self.accum.take(),
            size,
            self.accum_format,
            rt_sample,
            "sprite2d light accum",
        ));
        let Some(normal_view) = self.normal.as_ref().map(|target| target.view.clone()) else {
            return;
        };
        let Some(accum_view) = self.accum.as_ref().map(|target| target.view.clone()) else {
            return;
        };
        let Some(color_view) = self.color.as_ref().map(|target| target.view.clone()) else {
            return;
        };
        self.write_normals(d, &device.queue, encoder, &normal_view, input);
        self.write_shadows(d, &device.queue, encoder, input);
        self.write_lights(d, &device.queue, encoder, &accum_view, input);
        self.write_composite(d, &device.queue, encoder, &color_view, &accum_view, input);
    }

    fn write_shadows(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        input: &ShadeInput<'_>,
    ) {
        let _shadows = tracing::info_span!("sprite2d.shadow_rows").entered();
        if input.shadow_rows == 0 {
            return;
        }
        let rows = input
            .shadow_rows
            .min(device.limits().max_texture_dimension_2d.max(1));
        let shadow_size = UVec2::new(SHADOW_RES, rows);
        let rt_sample = wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING;
        self.shadow_color = Some(ensure_target(
            device,
            self.shadow_color.take(),
            shadow_size,
            self.shadow_format,
            rt_sample,
            "sprite2d shadow rows",
        ));
        self.shadow_depth = Some(ensure_target(
            device,
            self.shadow_depth.take(),
            shadow_size,
            wgpu::TextureFormat::Depth32Float,
            wgpu::TextureUsages::RENDER_ATTACHMENT,
            "sprite2d shadow depth",
        ));
        let (Some(color_view), Some(depth_view)) = (
            self.shadow_color.as_ref().map(|target| target.view.clone()),
            self.shadow_depth.as_ref().map(|target| target.view.clone()),
        ) else {
            return;
        };
        let params = ShadowUniform {
            row_count: rows as f32,
            shadow_res: SHADOW_RES as f32,
            _pad0: 0.0,
            _pad1: 0.0,
        };
        queue.write_buffer(&self.shadow_params_buffer, 0, bytemuck::bytes_of(&params));
        let segments = input.shadow_segments;
        if !segments.is_empty() {
            let bytes = std::mem::size_of_val(segments);
            self.shadow_segment_buffer = Some(grow_buffer(
                device,
                self.shadow_segment_buffer.take(),
                bytes,
                wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                "sprite2d shadow segments",
            ));
            if let Some(buffer) = self.shadow_segment_buffer.as_ref() {
                queue.write_buffer(buffer, 0, bytemuck::cast_slice(segments));
            }
        }
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("sprite2d shadow rows"),
            color_attachments: &[Some(attachment(
                &color_view,
                wgpu::LoadOp::Clear(wgpu::Color {
                    r: 2.0,
                    g: 0.0,
                    b: 0.0,
                    a: 0.0,
                }),
            ))],
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: &depth_view,
                depth_ops: Some(wgpu::Operations {
                    load: wgpu::LoadOp::Clear(1.0),
                    store: wgpu::StoreOp::Discard,
                }),
                stencil_ops: None,
            }),
            ..Default::default()
        });
        if segments.is_empty() {
            return;
        }
        let Some(buffer) = self.shadow_segment_buffer.as_ref() else {
            return;
        };
        let count = u32::try_from(segments.len()).unwrap_or(u32::MAX);
        pass.set_pipeline(&self.shadow);
        pass.set_bind_group(0, &self.shadow_params_bind, &[]);
        pass.set_vertex_buffer(0, buffer.slice(..std::mem::size_of_val(segments) as u64));
        pass.draw(0..6, 0..count);
    }

    fn write_normals(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        normal_view: &wgpu::TextureView,
        input: &ShadeInput<'_>,
    ) {
        let layers = input.layers;
        let normal_batches = input.normal_batches;
        let normal_binds = input.normal_binds;
        let instances = input.instances;
        let instance_bytes = input.instance_bytes;
        let view_bind = input.view_bind;
        if layers.is_empty() {
            clear_normal(encoder, normal_view);
            return;
        }
        let bytes = std::mem::size_of_val(layers);
        self.layer_buffer = Some(grow_buffer(
            device,
            self.layer_buffer.take(),
            bytes,
            wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            "sprite2d light layers",
        ));
        let Some(layer_buffer) = self.layer_buffer.as_ref() else {
            return;
        };
        queue.write_buffer(layer_buffer, 0, bytemuck::cast_slice(layers));
        let Some(instances) = instances else {
            clear_normal(encoder, normal_view);
            return;
        };
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("sprite2d normals"),
            color_attachments: &[Some(attachment(
                normal_view,
                wgpu::LoadOp::Clear(wgpu::Color {
                    r: 0.5,
                    g: 0.5,
                    b: 1.0,
                    a: 0.0,
                }),
            ))],
            ..Default::default()
        });
        pass.set_bind_group(0, view_bind, &[]);
        pass.set_vertex_buffer(0, instances.slice(..instance_bytes));
        pass.set_vertex_buffer(1, layer_buffer.slice(..bytes as u64));
        // In draw order, so the front sprite's normal and layer win whichever has a normal map. Both
        // batch lists split the same instances; each draw is one overlap of the two.
        for (color_bind, range) in input.color_batches {
            pass.set_bind_group(1, color_bind, &[]);
            let first = normal_batches.partition_point(|(_, run)| run.end <= range.start);
            for (image, run) in &normal_batches[first..] {
                if run.start >= range.end {
                    break;
                }
                let bind = image.and_then(|index| normal_binds.get(index as usize)?.as_ref());
                if let Some(bind) = bind {
                    pass.set_pipeline(&self.mapped);
                    pass.set_bind_group(2, bind, &[]);
                } else {
                    pass.set_pipeline(&self.flat);
                }
                pass.draw(0..6, run.start.max(range.start)..run.end.min(range.end));
            }
        }
    }

    fn write_lights(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        accum_view: &wgpu::TextureView,
        input: &ShadeInput<'_>,
    ) {
        let lights = input.lights;
        let ambient = input.ambient;
        let view_bind = input.view_bind;
        let size = input.size;
        let clear = wgpu::Color {
            r: f64::from(ambient[0] * self.store_scale),
            g: f64::from(ambient[1] * self.store_scale),
            b: f64::from(ambient[2] * self.store_scale),
            a: 1.0,
        };
        let shadow_rows_bound = if input.shadow_rows > 0 {
            self.shadow_color.as_ref().map_or(0, |target| target.size.y)
        } else {
            0
        };
        let key = (size.x, size.y, shadow_rows_bound);
        if self.load_key != Some(key) {
            let normal_view = self.normal.as_ref().map(|target| target.view.clone());
            let shadow_view = if shadow_rows_bound > 0 {
                self.shadow_color
                    .as_ref()
                    .map(|target| target.view.clone())
                    .unwrap_or_else(|| self.shadow_dummy.view.clone())
            } else {
                self.shadow_dummy.view.clone()
            };
            self.normal_bind = normal_view.as_ref().map(|view| {
                device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("sprite2d light normal+shadow"),
                    layout: &self.load_layout,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: wgpu::BindingResource::TextureView(view),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: wgpu::BindingResource::TextureView(&shadow_view),
                        },
                    ],
                })
            });
            self.load_key = Some(key);
        }
        let bytes = std::mem::size_of_val(lights).max(std::mem::size_of::<GpuLight>());
        self.light_buffer = Some(grow_buffer(
            device,
            self.light_buffer.take(),
            bytes,
            wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            "sprite2d lights",
        ));
        let (Some(buffer), Some(normal_bind)) = (self.light_buffer.as_ref(), self.normal_bind.as_ref())
        else {
            return;
        };
        if !lights.is_empty() {
            queue.write_buffer(buffer, 0, bytemuck::cast_slice(lights));
        }
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("sprite2d lights"),
            color_attachments: &[Some(attachment(accum_view, wgpu::LoadOp::Clear(clear)))],
            ..Default::default()
        });
        if lights.is_empty() {
            return;
        }
        pass.set_pipeline(&self.light);
        pass.set_bind_group(0, view_bind, &[]);
        pass.set_bind_group(2, normal_bind, &[]);
        pass.set_vertex_buffer(0, buffer.slice(..std::mem::size_of_val(lights) as u64));
        let count = u32::try_from(lights.len()).unwrap_or(u32::MAX);
        pass.draw(0..6, 0..count);
    }

    fn write_composite(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        color_view: &wgpu::TextureView,
        accum_view: &wgpu::TextureView,
        input: &ShadeInput<'_>,
    ) {
        let dest = input.dest;
        let dest_format = input.dest_format;
        let size = input.size;
        let bands = input.bands;
        let pipeline = self.composite_for(device, dest_format, input.blend_over);
        let params = CompositeUniform {
            bands: bands as f32,
            scale: self.reconstruct,
            _pad0: 0.0,
            _pad1: 0.0,
        };
        queue.write_buffer(&self.params_buffer, 0, bytemuck::bytes_of(&params));
        let key = (size.x, size.y, dest_format);
        if self.composite_key != Some(key) {
            self.composite_bind = Some(device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("sprite2d light composite"),
                layout: &self.composite_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: self.params_buffer.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(color_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::TextureView(accum_view),
                    },
                ],
            }));
            self.composite_key = Some(key);
        }
        let Some(bind) = self.composite_bind.as_ref() else {
            return;
        };
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("sprite2d light composite"),
            color_attachments: &[Some(attachment(dest, wgpu::LoadOp::Load))],
            ..Default::default()
        });
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(3, bind, &[]);
        pass.draw(0..6, 0..1);
    }

    fn composite_for(
        &mut self,
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
        blend_over: bool,
    ) -> wgpu::RenderPipeline {
        if let Some(found) = self.composite.get(&(format, blend_over)) {
            return found.clone();
        }
        // The sprite pass blends straight colors into its cleared target, which leaves them
        // premultiplied.
        let blend = blend_over.then_some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING);
        let target = [Some(color_target(format, blend))];
        let pipeline = pipeline(
            device,
            &self.shader,
            &self.composite_pipeline_layout,
            PipelineDesc {
                label: "sprite2d light composite",
                vs: "vs_composite",
                fs: "fs_composite",
                buffers: &[],
                targets: &target,
                constants: &[],
                depth_stencil: None,
            },
        );
        self.composite.insert((format, blend_over), pipeline.clone());
        pipeline
    }
}

fn accum_choice(adapter: &wgpu::Adapter) -> (wgpu::TextureFormat, f32, f32) {
    let features = adapter.get_texture_format_features(wgpu::TextureFormat::Rgba16Float);
    if features
        .allowed_usages
        .contains(wgpu::TextureUsages::RENDER_ATTACHMENT)
        && features
            .flags
            .contains(wgpu::TextureFormatFeatureFlags::BLENDABLE)
    {
        (wgpu::TextureFormat::Rgba16Float, 1.0, 1.0)
    } else {
        (wgpu::TextureFormat::Rgba8Unorm, 0.5, 2.0)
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

fn additive_blend() -> wgpu::BlendState {
    wgpu::BlendState {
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
    }
}

fn color_target(format: wgpu::TextureFormat, blend: Option<wgpu::BlendState>) -> wgpu::ColorTargetState {
    wgpu::ColorTargetState {
        format,
        blend,
        write_mask: wgpu::ColorWrites::ALL,
    }
}

struct PipelineDesc<'a> {
    label: &'a str,
    vs: &'a str,
    fs: &'a str,
    buffers: &'a [Option<wgpu::VertexBufferLayout<'a>>],
    targets: &'a [Option<wgpu::ColorTargetState>],
    constants: &'a [(&'a str, f64)],
    depth_stencil: Option<wgpu::DepthStencilState>,
}

fn pipeline(
    device: &wgpu::Device,
    shader: &wgpu::ShaderModule,
    layout: &wgpu::PipelineLayout,
    desc: PipelineDesc<'_>,
) -> wgpu::RenderPipeline {
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(desc.label),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some(desc.vs),
            compilation_options: wgpu::PipelineCompilationOptions {
                constants: desc.constants,
                ..Default::default()
            },
            buffers: desc.buffers,
        },
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: desc.depth_stencil,
        multisample: wgpu::MultisampleState::default(),
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some(desc.fs),
            compilation_options: wgpu::PipelineCompilationOptions {
                constants: desc.constants,
                ..Default::default()
            },
            targets: desc.targets,
        }),
        multiview_mask: None,
        cache: regia_render::pipeline_cache::cache_for(device).as_deref(),
    })
}

fn ensure_target(
    device: &wgpu::Device,
    current: Option<ScreenTarget>,
    size: UVec2,
    format: wgpu::TextureFormat,
    usage: wgpu::TextureUsages,
    label: &str,
) -> ScreenTarget {
    let size = UVec2::new(size.x.max(1), size.y.max(1));
    if let Some(target) = current
        && target.size == size
        && target.format == format
    {
        return target;
    }
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width: size.x,
            height: size.y,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    ScreenTarget {
        _texture: texture,
        view,
        size,
        format,
    }
}

fn grow_buffer(
    device: &wgpu::Device,
    current: Option<wgpu::Buffer>,
    bytes: usize,
    usage: wgpu::BufferUsages,
    label: &str,
) -> wgpu::Buffer {
    let need = bytes.max(4);
    if let Some(buffer) = current
        && buffer.size() >= need as u64
    {
        return buffer;
    }
    let cap = need.checked_next_power_of_two().unwrap_or(need).max(256);
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size: cap as u64,
        usage,
        mapped_at_creation: false,
    })
}

fn attachment<'a>(
    view: &'a wgpu::TextureView,
    load: wgpu::LoadOp<wgpu::Color>,
) -> wgpu::RenderPassColorAttachment<'a> {
    wgpu::RenderPassColorAttachment {
        view,
        depth_slice: None,
        resolve_target: None,
        ops: wgpu::Operations {
            load,
            store: wgpu::StoreOp::Store,
        },
    }
}

fn clear_normal(encoder: &mut wgpu::CommandEncoder, view: &wgpu::TextureView) {
    let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("sprite2d normals"),
        color_attachments: &[Some(attachment(
            view,
            wgpu::LoadOp::Clear(wgpu::Color {
                r: 0.5,
                g: 0.5,
                b: 1.0,
                a: 0.0,
            }),
        ))],
        ..Default::default()
    });
}
