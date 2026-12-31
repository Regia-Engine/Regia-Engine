// SPDX-License-Identifier: MPL-2.0
//! Optional compute state of the shallow-water sediment layer (spec 148 § 14).

use bytemuck::Zeroable;
use regia_render::{RenderDevice, RenderError};

use super::gpu::whole_entry;
use super::sediment::{SedimentBed, SedimentParams};
use super::{SedimentConfig, ShallowDisc, ShallowWindow};
use crate::SwashBedSource;

const SHADER: &str = include_str!("sediment.wgsl");
const NAME: &str = "sediment.wgsl";

pub(super) struct SedimentGpu {
    pub buffers: [wgpu::Buffer; 2],
    params: [wgpu::Buffer; 2],
    material: wgpu::Buffer,
    ground: SedimentBed,
    pipeline: wgpu::ComputePipeline,
    /// Indexed by the previous water buffer, then by whether a dig also stirs the water.
    groups: [[wgpu::BindGroup; 2]; 2],
}

impl SedimentGpu {
    pub fn new(
        device: &RenderDevice,
        water: &[wgpu::Buffer; 2],
        window: ShallowWindow,
        config: &SedimentConfig,
        bed: &dyn SwashBedSource,
    ) -> Result<Self, RenderError> {
        let _span = tracing::info_span!(target: "regia_terrain", "shallow_sediment_build").entered();
        let gpu = &device.device;
        let scope = gpu.push_error_scope(wgpu::ErrorFilter::Validation);
        let module = gpu.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some(NAME),
            source: regia_render::wgsl_source(SHADER),
        });
        let pipeline = gpu.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some(NAME),
            layout: None,
            module: &module,
            entry_point: Some("sediment"),
            compilation_options: Default::default(),
            cache: regia_render::pipeline_cache::cache_for(gpu).as_deref(),
        });
        if let Some(error) = regia_core::tasks::block_on(scope.pop()) {
            return Err(RenderError::Shader(format!("{NAME}: {error}")));
        }
        let buffer = |label, size, usage| {
            gpu.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size,
                usage,
                mapped_at_creation: false,
            })
        };
        let upload = wgpu::BufferUsages::COPY_DST;
        let storage = wgpu::BufferUsages::STORAGE;
        let buffers = [0, 1].map(|_| {
            buffer(
                "shallow sediment",
                water[0].size(),
                upload | storage | wgpu::BufferUsages::COPY_SRC,
            )
        });
        let params = [0, 1].map(|_| {
            buffer(
                "sediment parameters",
                size_of::<SedimentParams>() as u64,
                upload | wgpu::BufferUsages::UNIFORM,
            )
        });
        let material = buffer("bed mobility", water[0].size() / 4, upload | storage);
        let layout = pipeline.get_bind_group_layout(0);
        let groups = [0, 1].map(|from| {
            [0, 1].map(|dig| {
                gpu.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some(NAME),
                    layout: &layout,
                    entries: &[
                        whole_entry(0, &params[dig]),
                        whole_entry(1, &water[1 - from]),
                        whole_entry(2, &buffers[from]),
                        whole_entry(3, &material),
                        whole_entry(4, &buffers[1 - from]),
                    ],
                })
            })
        });
        let mut state = Self {
            buffers,
            params,
            material,
            ground: SedimentBed::default(),
            pipeline,
            groups,
        };
        state.sample(
            &device.queue,
            window,
            config,
            bed,
            [0, 0, window.size, window.size],
        );
        Ok(state)
    }

    pub fn bytes(&self) -> u64 {
        self.buffers
            .iter()
            .chain(&self.params)
            .map(wgpu::Buffer::size)
            .sum::<u64>()
            + self.material.size()
    }

    pub fn sample(
        &mut self,
        queue: &wgpu::Queue,
        window: ShallowWindow,
        config: &SedimentConfig,
        bed: &dyn SwashBedSource,
        rect: [u32; 4],
    ) {
        self.ground.sample(window, config, bed, rect);
        let start = (rect[1] * window.size) as usize;
        let end = (rect[3] * window.size) as usize;
        queue.write_buffer(
            &self.material,
            start as u64 * 4,
            bytemuck::cast_slice(&self.ground.mobility[start..end]),
        );
    }

    pub fn dig(&mut self, disc: Option<ShallowDisc>) {
        self.ground.dig(disc);
    }

    pub fn discard_digs(&mut self) {
        self.ground.digs.clear();
    }

    /// Digs are impulses. Later substeps use the body list alone.
    pub fn prepare(
        &mut self,
        queue: &wgpu::Queue,
        window: ShallowWindow,
        config: &SedimentConfig,
        dt: f32,
        discs: &[ShallowDisc],
    ) -> bool {
        let params = SedimentParams::new(window, config, dt, discs, &[]);
        queue.write_buffer(&self.params[0], 0, bytemuck::bytes_of(&params));
        let dig = !self.ground.digs.is_empty();
        if dig {
            let with_digs = SedimentParams::new(window, config, dt, discs, &self.ground.digs);
            queue.write_buffer(&self.params[1], 0, bytemuck::bytes_of(&with_digs));
            self.ground.digs.clear();
        }
        dig
    }

    pub fn prepare_move(&self, queue: &wgpu::Queue, size: u32, shift: [i32; 2]) {
        let params = SedimentParams {
            grid: [size as i32, -1, shift[0], shift[1]],
            ..SedimentParams::zeroed()
        };
        queue.write_buffer(&self.params[0], 0, bytemuck::bytes_of(&params));
    }

    pub fn dispatch(&self, pass: &mut wgpu::ComputePass<'_>, size: u32, from: usize, dig: bool) {
        let groups = size.div_ceil(8);
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &self.groups[from][usize::from(dig)], &[]);
        pass.dispatch_workgroups(groups, groups, 1);
    }
}

pub(super) fn contract_row() -> regia_render::ContractRow {
    regia_render::contract_row!(
        "sediment.wgsl",
        "SedimentParams",
        SedimentParams {
            grid,
            step,
            rates,
            discs
        }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sediment_shader_parses_and_passes_dx12_checks() {
        naga::front::wgsl::parse_str(SHADER).expect("sediment shader");
        let layout = regia_render::wgsl_function_layout_errors(NAME, SHADER).expect("layout check");
        assert!(layout.is_empty(), "{layout:?}");
        let problems = regia_render::shader_hlsl::wgsl_dx12_problems(&[(NAME, SHADER)]);
        assert!(problems.is_empty(), "{problems:?}");
    }
}
