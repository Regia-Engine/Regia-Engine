// SPDX-License-Identifier: MPL-2.0
//! Build the saved pipeline descriptors on the install device using checked wgpu entry points.

use super::*;
use std::borrow::Cow;
use std::collections::HashMap;

impl PrepareRecord {
    #[tracing::instrument(skip_all, fields(scene = self.scene(), pipelines = self.pipeline_count()))]
    pub(in crate::prepare) fn replay(&self, device: &RenderDevice) -> Result<(), String> {
        let d = &device.device;
        if !d.features().contains(wgpu::Features::PIPELINE_CACHE)
            && pipeline_cache::dxil_cache_report().is_none()
        {
            return Err("record replay requires a persistent pipeline or DX12 shader cache".into());
        }
        let mut modules = HashMap::new();
        for (key, shader) in &self.data.shaders {
            crate::pipeline_warm::warm_checkpoint().map_err(|e| e.to_string())?;
            let (label, source) = match shader {
                Shader::Wgsl { label, source } => (
                    Some(label.as_str()),
                    wgpu::ShaderSource::Wgsl(Cow::Borrowed(source)),
                ),
                Shader::Naga(encoded) => {
                    let module = ron::from_str::<naga::Module>(encoded)
                        .map_err(|e| format!("recorded shader {key}: {e}"))?;
                    (None, wgpu::ShaderSource::Naga(Cow::Owned(module)))
                }
            };
            let shader = checked(d, key, || {
                d.create_shader_module(wgpu::ShaderModuleDescriptor { label, source })
            })?;
            modules.insert(key.as_str(), shader);
        }
        let mut layouts = HashMap::new();
        for pipeline in &self.data.pipelines {
            crate::pipeline_warm::warm_checkpoint().map_err(|e| e.to_string())?;
            let layout = match layouts.entry(&pipeline.layout) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(checked(d, &pipeline.label, || pipeline.layout.build(d))?)
                }
            };
            let result = checked(d, &pipeline.label, || pipeline.build(device, layout, &modules))?;
            result?;
        }
        Ok(())
    }
}

fn checked<T>(device: &wgpu::Device, label: &str, build: impl FnOnce() -> T) -> Result<T, String> {
    let internal = device.push_error_scope(wgpu::ErrorFilter::Internal);
    let memory = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
    let validation = device.push_error_scope(wgpu::ErrorFilter::Validation);
    let result = build();
    let errors = [validation, memory, internal].map(|scope| regia_core::tasks::block_on(scope.pop()));
    match errors.into_iter().flatten().next() {
        Some(error) => Err(format!("recorded {label}: {error}")),
        None => Ok(result),
    }
}

impl Layout {
    fn build(&self, device: &wgpu::Device) -> wgpu::PipelineLayout {
        let groups: Vec<_> = self
            .groups
            .iter()
            .map(|g| {
                g.as_ref().map(|entries| {
                    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor { label: None, entries })
                })
            })
            .collect();
        let refs: Vec<_> = groups.iter().map(Option::as_ref).collect();
        device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &refs,
            immediate_size: self.immediate_size,
        })
    }
}

impl Stage {
    fn constants(&self) -> Vec<(&str, f64)> {
        self.constants.iter().map(|(k, v)| (k.as_str(), *v)).collect()
    }
    fn options<'a>(&self, constants: &'a [(&'a str, f64)]) -> wgpu::PipelineCompilationOptions<'a> {
        wgpu::PipelineCompilationOptions {
            constants,
            zero_initialize_workgroup_memory: self.zero_initialize,
        }
    }
    fn module<'a>(
        &self,
        modules: &'a HashMap<&str, wgpu::ShaderModule>,
    ) -> Result<&'a wgpu::ShaderModule, String> {
        modules
            .get(self.shader.as_str())
            .ok_or_else(|| format!("missing shader {}", self.shader))
    }
}

impl Pipeline {
    fn build(
        &self,
        device: &RenderDevice,
        layout: &wgpu::PipelineLayout,
        modules: &HashMap<&str, wgpu::ShaderModule>,
    ) -> Result<(), String> {
        let cache = pipeline_cache::cache_for(device);
        if cache.is_none() && device.capabilities.backend != wgpu::Backend::Dx12 {
            return Err("no persistent pipeline cache is attached to the replay device".into());
        }
        let d = device.tracked();
        match &self.kind {
            PipelineKind::Compute { stage } => {
                let _ = d.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                    label: Some(&self.label),
                    layout: Some(layout),
                    module: stage.module(modules)?,
                    entry_point: Some(&stage.entry),
                    compilation_options: stage.options(&stage.constants()),
                    cache: cache.as_deref(),
                });
            }
            PipelineKind::Render(render) => {
                let RenderDescriptor {
                    vertex,
                    buffers,
                    fragment,
                    targets,
                    primitive,
                    depth_stencil,
                    multisample,
                    multiview_mask,
                } = render.as_ref();
                let buffers: Vec<_> = buffers
                    .iter()
                    .map(|b| {
                        b.as_ref().map(|b| wgpu::VertexBufferLayout {
                            array_stride: b.stride,
                            step_mode: b.step,
                            attributes: &b.attributes,
                        })
                    })
                    .collect();
                let fragment_constants = fragment.as_ref().map(Stage::constants).unwrap_or_default();
                let fragment = if let Some(stage) = fragment {
                    Some(wgpu::FragmentState {
                        module: stage.module(modules)?,
                        entry_point: Some(&stage.entry),
                        compilation_options: stage.options(&fragment_constants),
                        targets,
                    })
                } else {
                    None
                };
                let _ = d.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some(&self.label),
                    layout: Some(layout),
                    vertex: wgpu::VertexState {
                        module: vertex.module(modules)?,
                        entry_point: Some(&vertex.entry),
                        compilation_options: vertex.options(&vertex.constants()),
                        buffers: &buffers,
                    },
                    primitive: *primitive,
                    depth_stencil: depth_stencil.clone(),
                    multisample: *multisample,
                    fragment,
                    multiview_mask: *multiview_mask,
                    cache: cache.as_deref(),
                });
            }
        }
        Ok(())
    }
}
