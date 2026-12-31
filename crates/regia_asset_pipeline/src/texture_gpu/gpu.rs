// SPDX-License-Identifier: MIT OR Apache-2.0
// Ported from storytold/texturecraft @ 8d5f47c709968382cc99a07f168f26ec5fb6a6a9 (MIT OR Apache-2.0),
// crates/render/src/gpu_orm_export.rs (https://github.com/storytold/texturecraft); used here
// under the MIT licence.
//
// Copyright (c) 2026 ArtCraft Team and the TextureCraft contributors
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.
//
// Regia Engine changes: buffers hold whole working images that later passes read, so a chain of
// effects is one submission and only a pack copies to a mapped buffer; a declined job carries its
// reason; the uniforms hold the channel selection and the sRGB thresholds.
//! The GPU path: working images in storage buffers, one submission per chain, one readback per pack.

use std::sync::{Arc, Mutex, PoisonError};

use regia_render::RenderDevice;
use regia_render::compile_budget::with_compile_slot;

use super::cpu::{SRGB_THRESHOLDS, Texel};
use super::effects::Pass;
use super::{PackSlot, Stats, TextureEncoding, TextureGpuError, codes};

/// Matches `@workgroup_size` in both shaders.
const WORKGROUP_THREADS: u32 = 64;
/// Storage buffers of the pack shader: four images and the output.
const STORAGE_BINDINGS: u32 = 5;
/// Bytes of one working texel.
pub(super) const TEXEL_BYTES: u64 = size_of::<Texel>() as u64;
/// The `image` value of a constant channel in `texture-pack.wgsl`.
const CONSTANT_SLOT: u32 = 4;

/// `EffectParams` in `texture-effect.wgsl`.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct EffectParams {
    width: u32,
    height: u32,
    kind: u32,
    radius: u32,
    select: [u32; 4],
    values: [u32; 4],
}

/// `PackParams` in `texture-pack.wgsl`.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct PackParams {
    width: u32,
    height: u32,
    srgb: u32,
    pad: u32,
    image: [u32; 4],
    channel: [u32; 4],
    invert: [u32; 4],
    thresholds: [u32; 256],
}

/// The registry rows of this module's uniforms (`cargo xtask check-shaders`, ADR-3002).
#[must_use]
pub fn shader_contract_rows() -> Vec<regia_render::ContractRow> {
    vec![
        regia_render::contract_row!(
            "texture-effect.wgsl",
            "EffectParams",
            EffectParams {
                width,
                height,
                kind,
                radius,
                select,
                values
            }
        ),
        regia_render::contract_row!(
            "texture-pack.wgsl",
            "PackParams",
            PackParams {
                width,
                height,
                srgb,
                pad,
                image,
                channel,
                invert,
                thresholds
            }
        ),
    ]
}

struct Pipelines {
    effect: wgpu::ComputePipeline,
    pack: wgpu::ComputePipeline,
}

/// A device with the texture pipelines, compiled on first use.
pub(super) struct Gpu {
    device: RenderDevice,
    pipelines: Mutex<Option<Arc<Pipelines>>>,
}

fn limit(message: String) -> TextureGpuError {
    TextureGpuError::new(codes::LIMIT, message)
}

fn failed(message: impl std::fmt::Display) -> TextureGpuError {
    TextureGpuError::new(codes::DEVICE, message.to_string())
}

impl Gpu {
    pub(super) fn new(device: &RenderDevice) -> Self {
        Self {
            device: device.clone(),
            pipelines: Mutex::new(None),
        }
    }

    pub(super) fn device_id(&self) -> u64 {
        self.device.device_id()
    }

    /// Runs `f` and turns a validation or out-of-memory error it raises into a declined job.
    fn scoped<T>(&self, what: &str, f: impl FnOnce() -> T) -> Result<T, TextureGpuError> {
        let device = &self.device.device;
        let memory = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
        let validation = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let value = f();
        let validation = regia_core::tasks::block_on(validation.pop());
        let memory = regia_core::tasks::block_on(memory.pop());
        match memory.or(validation) {
            Some(error) => Err(failed(format_args!("{what}: {error}"))),
            None => Ok(value),
        }
    }

    fn pipelines(&self) -> Result<Arc<Pipelines>, TextureGpuError> {
        let mut slot = self.pipelines.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(pipelines) = slot.as_ref() {
            return Ok(Arc::clone(pipelines));
        }
        let device = &self.device.device;
        let compile = |label, source: &'static str, entry_point| {
            let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some(label),
                source: wgpu::ShaderSource::Wgsl(source.into()),
            });
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(label),
                layout: None,
                module: &module,
                entry_point: Some(entry_point),
                compilation_options: Default::default(),
                cache: regia_render::pipeline_cache::cache_for(device).as_deref(),
            })
        };
        let pipelines = self.scoped("texture pipelines", || {
            with_compile_slot(|| Pipelines {
                effect: compile(
                    "texture effect",
                    include_str!("texture-effect.wgsl"),
                    "run_effect",
                ),
                pack: compile("texture pack", include_str!("texture-pack.wgsl"), "pack"),
            })
        })?;
        Ok(Arc::clone(slot.insert(Arc::new(pipelines))))
    }

    /// The dispatch size for `texels`, or why this device cannot run the job.
    pub(super) fn groups(&self, texels: u64) -> Result<(u32, u32), TextureGpuError> {
        let limits = self.device.device.limits();
        let binding = limits.max_storage_buffer_binding_size.min(limits.max_buffer_size);
        let bytes = texels * TEXEL_BYTES;
        if bytes > binding {
            return Err(limit(format!(
                "the working image needs a {bytes}-byte buffer; this device binds at most {binding}"
            )));
        }
        if limits.max_storage_buffers_per_shader_stage < STORAGE_BINDINGS
            || limits.max_compute_invocations_per_workgroup < WORKGROUP_THREADS
            || limits.max_compute_workgroup_size_x < WORKGROUP_THREADS
        {
            return Err(limit("this device's compute limits are too small".into()));
        }
        let most = limits.max_compute_workgroups_per_dimension;
        let groups = u32::try_from(texels.div_ceil(u64::from(WORKGROUP_THREADS)))
            .map_err(|_| limit(format!("{texels} texels need too many workgroups")))?;
        let columns = groups.min(most);
        if columns == 0 || groups.div_ceil(columns) > most {
            return Err(limit(format!("{texels} texels need too many workgroups")));
        }
        Ok((columns, groups.div_ceil(columns)))
    }

    fn buffer(&self, label: &str, size: u64, usage: wgpu::BufferUsages) -> wgpu::Buffer {
        self.device.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size,
            usage,
            mapped_at_creation: false,
        })
    }

    fn uniform(&self, label: &str, params: &impl bytemuck::NoUninit) -> wgpu::Buffer {
        let bytes = bytemuck::bytes_of(params);
        let buffer = self.buffer(
            label,
            bytes.len() as u64,
            wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        );
        self.device.queue.write_buffer(&buffer, 0, bytes);
        buffer
    }

    fn bind(&self, pipeline: &wgpu::ComputePipeline, buffers: &[&wgpu::Buffer]) -> wgpu::BindGroup {
        let entries: Vec<_> = buffers
            .iter()
            .zip(0u32..)
            .map(|(buffer, binding)| wgpu::BindGroupEntry {
                binding,
                resource: buffer.as_entire_binding(),
            })
            .collect();
        self.device.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("texture job"),
            layout: &pipeline.get_bind_group_layout(0),
            entries: &entries,
        })
    }

    /// Uploads a converted source.
    pub(super) fn upload(&self, texels: &[Texel], stats: &Stats) -> Result<wgpu::Buffer, TextureGpuError> {
        let _span = tracing::info_span!("texture_gpu_upload").entered();
        self.groups(texels.len() as u64)?;
        let bytes: Vec<u8> = texels.iter().flatten().flat_map(|v| v.to_le_bytes()).collect();
        let buffer = self.scoped("texture upload", || {
            let buffer = self.buffer(
                "texture source",
                bytes.len() as u64,
                wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::COPY_SRC,
            );
            self.device.queue.write_buffer(&buffer, 0, &bytes);
            buffer
        })?;
        stats.upload(bytes.len() as u64);
        Ok(buffer)
    }

    /// Runs `passes` over `source` in one submission and returns the result's buffer. Two buffers
    /// alternate, whatever the length of the chain; `source` is only read.
    pub(super) fn run_chain(
        &self,
        source: &wgpu::Buffer,
        (width, height): (u32, u32),
        passes: &[Pass],
        stats: &Stats,
    ) -> Result<wgpu::Buffer, TextureGpuError> {
        let _span = tracing::info_span!("texture_gpu_chain", passes = passes.len()).entered();
        let (columns, rows) = self.groups(u64::from(width) * u64::from(height))?;
        let pipelines = self.pipelines()?;
        let result = self.scoped("texture effects", || {
            let work = || {
                self.buffer(
                    "texture work",
                    source.size(),
                    wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
                )
            };
            let mut encoder = self
                .device
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("texture effects"),
                });
            let mut input = source.clone();
            let mut spare = None;
            for (i, pass) in passes.iter().enumerate() {
                let output = spare.take().unwrap_or_else(work);
                let params = self.uniform(
                    "texture effect",
                    &EffectParams {
                        width,
                        height,
                        kind: pass.kind.code(),
                        radius: pass.radius,
                        select: pass.select,
                        values: pass.values,
                    },
                );
                let group = self.bind(&pipelines.effect, &[&params, &input, &output]);
                let mut compute = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                    label: Some("texture effect"),
                    timestamp_writes: None,
                });
                compute.set_pipeline(&pipelines.effect);
                compute.set_bind_group(0, &group, &[]);
                compute.dispatch_workgroups(columns, rows, 1);
                drop(compute);
                let read = std::mem::replace(&mut input, output);
                // The first pass read the source, which other effects share.
                spare = (i > 0).then_some(read);
            }
            self.device.queue.submit([encoder.finish()]);
            input
        })?;
        stats.dispatched(passes.len() as u64);
        Ok(result)
    }

    /// Packs channels of `images` into RGBA8 and reads the result back.
    pub(super) fn pack(
        &self,
        images: &[&wgpu::Buffer],
        (width, height): (u32, u32),
        slots: &[PackSlot; 4],
        encoding: TextureEncoding,
        stats: &Stats,
    ) -> Result<Vec<u8>, TextureGpuError> {
        let _span = tracing::info_span!("texture_gpu_pack").entered();
        let texels = u64::from(width) * u64::from(height);
        let (columns, rows) = self.groups(texels)?;
        let pipelines = self.pipelines()?;
        let bytes = texels * 4;
        let [mut image, mut channel, mut invert] = [[0u32; 4]; 3];
        for (i, slot) in slots.iter().enumerate() {
            match *slot {
                PackSlot::Constant(value) => {
                    image[i] = CONSTANT_SLOT;
                    channel[i] = u32::from(value);
                }
                PackSlot::Image {
                    image: source,
                    channel: from,
                    invert: inverted,
                } => {
                    image[i] = source as u32;
                    channel[i] = from as u32;
                    invert[i] = u32::from(inverted);
                }
            }
        }
        let (staging, submission) = self.scoped("texture pack", || {
            let params = self.uniform(
                "texture pack",
                &PackParams {
                    width,
                    height,
                    srgb: u32::from(encoding == TextureEncoding::Srgb),
                    pad: 0,
                    image,
                    channel,
                    invert,
                    thresholds: *SRGB_THRESHOLDS,
                },
            );
            // An unused binding still needs a buffer; nothing reads it.
            let unused = self.buffer("texture pack unused", TEXEL_BYTES, wgpu::BufferUsages::STORAGE);
            let output = self.buffer(
                "texture pack",
                bytes,
                wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            );
            let source = |i: usize| images.get(i).copied().unwrap_or(&unused);
            let group = self.bind(
                &pipelines.pack,
                &[&params, source(0), source(1), source(2), source(3), &output],
            );
            let mut encoder = self
                .device
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("texture pack"),
                });
            let mut compute = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("texture pack"),
                timestamp_writes: None,
            });
            compute.set_pipeline(&pipelines.pack);
            compute.set_bind_group(0, &group, &[]);
            compute.dispatch_workgroups(columns, rows, 1);
            drop(compute);
            self.copy_and_submit(encoder, &output, bytes)
        })?;
        stats.dispatched(1);
        self.read_mapped(&staging, submission, bytes, stats)
    }

    /// The texels of a working image.
    pub(super) fn download(
        &self,
        image: &wgpu::Buffer,
        stats: &Stats,
    ) -> Result<Vec<Texel>, TextureGpuError> {
        let (staging, submission) = self.scoped("texture download", || {
            let encoder = self
                .device
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("texture download"),
                });
            self.copy_and_submit(encoder, image, image.size())
        })?;
        let bytes = self.read_mapped(&staging, submission, image.size(), stats)?;
        Ok(bytes
            .as_chunks::<8>()
            .0
            .iter()
            .map(|px| std::array::from_fn(|c| u16::from_le_bytes([px[2 * c], px[2 * c + 1]])))
            .collect())
    }

    fn copy_and_submit(
        &self,
        mut encoder: wgpu::CommandEncoder,
        from: &wgpu::Buffer,
        bytes: u64,
    ) -> (wgpu::Buffer, wgpu::SubmissionIndex) {
        let staging = self.buffer(
            "texture readback",
            bytes,
            wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        );
        encoder.copy_buffer_to_buffer(from, 0, &staging, 0, bytes);
        let submission = self.device.queue.submit([encoder.finish()]);
        (staging, submission)
    }

    fn read_mapped(
        &self,
        staging: &wgpu::Buffer,
        submission: wgpu::SubmissionIndex,
        bytes: u64,
        stats: &Stats,
    ) -> Result<Vec<u8>, TextureGpuError> {
        let (sender, receiver) = std::sync::mpsc::channel();
        staging.slice(..).map_async(wgpu::MapMode::Read, move |result| {
            // The receiver is gone only when the wait below already failed.
            let _ = sender.send(result);
        });
        self.device
            .device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(submission),
                timeout: None,
            })
            .map_err(failed)?;
        receiver.recv().map_err(failed)?.map_err(failed)?;
        let out = staging.slice(..).get_mapped_range().map_err(failed)?.to_vec();
        staging.unmap();
        stats.read_back(bytes);
        Ok(out)
    }
}
