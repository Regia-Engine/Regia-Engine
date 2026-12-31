// SPDX-License-Identifier: MPL-2.0
//! Render-pass copies shared by host-pass MSAA expansion and optional frame generation.

use crate::RenderError;
use crate::compile_budget::CompileDevice as _;
use crate::frame_work::counted::*;

/// Which copy [`BlitPipelines::record`] makes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BlitSource {
    /// A source of the target's own format: the target ends with the same values.
    SameFormat,
    /// The interpolator's output, written to a target with this encoding: sRGB-encoded values to
    /// an sRGB view need decoding first.
    Interpolated,
}

/// The copy onto the present target, as a render pass (a swap-chain image is rarely a copy
/// destination).
#[derive(Default)]
pub struct BlitPipelines {
    base: Option<(wgpu::ShaderModule, wgpu::BindGroupLayout, wgpu::PipelineLayout)>,
    /// The pipelines built so far: a window has two at most, so a scan is enough.
    pipelines: Vec<((wgpu::TextureFormat, bool, u32), wgpu::RenderPipeline)>,
    /// Bind groups by source view (four in steady state: two scenes, the output, the debug image).
    groups: crate::bind_cache::BindCache<wgpu::TextureView, wgpu::BindGroup>,
}

impl BlitPipelines {
    fn pipeline(
        &mut self,
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
        decode: bool,
        samples: u32,
    ) -> Result<(), RenderError> {
        if self
            .pipelines
            .iter()
            .any(|(key, _)| *key == (format, decode, samples))
        {
            return Ok(());
        }
        if self.base.is_none() {
            let module = crate::shader_lib::compose_source(
                crate::frame_gen::wgsl::BLIT,
                "frame_gen blit",
                std::collections::HashMap::new(),
            )?;
            let module = device.compile_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("frame_gen blit"),
                source: wgpu::ShaderSource::Naga(std::borrow::Cow::Owned(module)),
            });
            let bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("frame_gen blit"),
                entries: &[wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: false },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                }],
            });
            let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("frame_gen blit"),
                bind_group_layouts: &[Some(&bgl)],
                immediate_size: 0,
            });
            self.base = Some((module, bgl, layout));
        }
        let Some((module, _, layout)) = self.base.as_ref() else {
            return Err(RenderError::Shader("frame_gen blit base missing".into()));
        };
        let pipeline = device.compile_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("frame_gen blit"),
            layout: Some(layout),
            vertex: wgpu::VertexState {
                module,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState {
                count: samples,
                ..Default::default()
            },
            fragment: Some(wgpu::FragmentState {
                module,
                entry_point: Some(if decode { "fs_decode_srgb" } else { "fs_copy" }),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: crate::pipeline_cache::cache_for(device).as_deref(),
        });
        self.pipelines.push(((format, decode, samples), pipeline));
        Ok(())
    }

    /// Copies `source` over all of `target`, broadcasting to every sample of a multisampled target.
    ///
    /// # Errors
    /// The blit shader failed to compile.
    pub fn record(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        source: &wgpu::TextureView,
        kind: BlitSource,
        target: &wgpu::TextureView,
        target_format: wgpu::TextureFormat,
    ) -> Result<(), RenderError> {
        let decode = kind == BlitSource::Interpolated && target_format.is_srgb();
        let samples = target.texture().sample_count();
        self.pipeline(device, target_format, decode, samples)?;
        let Some((_, bgl, _)) = self.base.as_ref() else {
            return Err(RenderError::Shader("frame_gen blit base missing".into()));
        };
        let group = self.groups.get_or_insert_with(source.clone(), || {
            crate::device::TrackedDevice::observe(device).create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("frame_gen blit"),
                layout: bgl,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(source),
                }],
            })
        });
        let Some((_, pipeline)) = self
            .pipelines
            .iter()
            .find(|(key, _)| *key == (target_format, decode, samples))
        else {
            return Err(RenderError::Shader("frame_gen blit pipeline missing".into()));
        };
        let mut pass = encoder.counted_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("frame_gen blit"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            ..Default::default()
        });
        pass.counted_set_pipeline(pipeline);
        pass.counted_set_bind_group(0, &group, &[]);
        pass.counted_draw(0..3, 0..1);
        Ok(())
    }

    /// Forgets the bind groups of images that are gone.
    #[cfg(feature = "frame-gen")]
    pub fn clear_groups(&mut self) {
        self.groups.clear();
    }
}
