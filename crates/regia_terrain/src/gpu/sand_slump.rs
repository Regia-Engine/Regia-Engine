// SPDX-License-Identifier: MPL-2.0
//! GPU compute pass for integer-millimeter sand slumping (ADR-16944).
//!
//! Dispatches `sand_slump.wgsl` over a local height window using ping-pong `i32` height buffers
//! and packed per-cell metadata (`live`, `moisture_milli`, `material_id`). Results are bit-equal
//! to [`crate::sand_slump::relax_height_grid_materials`].

use regia_core::clock::Instant;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use regia_app::prelude::*;
use regia_render::RenderDevice;

use crate::sand_slump::{
    MAX_SLUMP_ITERATIONS, MAX_STABLE_RATE_Q16, MOISTURE_MILLI_MAX, SandLawQ, SandRelaxRequest,
    SandSlumpStats, axis_rate_q16, max_live_axis_drop,
};

/// Compute shader source for integer-millimeter sand slumping. Listed in
/// [`crate::gpu::shader_sources`].
pub const SAND_SLUMP_WGSL: &str = include_str!("sand_slump.wgsl");

/// Uniform layout mirroring `SandSlumpParams` in `sand_slump.wgsl`.
#[repr(C)]
#[derive(Clone, Copy, Debug, bytemuck::Pod, bytemuck::Zeroable)]
pub(crate) struct SandSlumpParamsGpu {
    pub width: u32,
    pub height: u32,
    pub spacing_x_mm: i32,
    pub spacing_z_mm: i32,
    pub rate_x_q16: u32,
    pub min_mm: i32,
    pub max_mm: i32,
    pub pass_index: u32,
    pub law_count: u32,
    pub rate_z_q16: u32,
    pub _pad0: u32,
    pub _pad1: u32,
}

/// Storage struct mirroring `SandLawGpu` in `sand_slump.wgsl`.
#[repr(C)]
#[derive(Clone, Copy, Debug, bytemuck::Pod, bytemuck::Zeroable)]
pub(crate) struct SandLawGpu {
    pub dry_q16: u32,
    pub wet_q16: u32,
    pub soaked_q16: u32,
    pub wet_at_milli: u32,
    pub soaked_at_milli: u32,
    pub _pad0: u32,
    pub _pad1: u32,
    pub _pad2: u32,
}

impl From<SandLawQ> for SandLawGpu {
    fn from(law: SandLawQ) -> Self {
        Self {
            dry_q16: law.dry_q16,
            wet_q16: law.wet_q16,
            soaked_q16: law.soaked_q16,
            wet_at_milli: u32::from(law.wet_at_milli),
            soaked_at_milli: u32::from(law.soaked_at_milli),
            _pad0: 0,
            _pad1: 0,
            _pad2: 0,
        }
    }
}

/// Outcome of one GPU sand-slump dispatch batch.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SandSlumpGpuResult {
    /// Relaxation statistics matching the CPU reference.
    pub stats: SandSlumpStats,
    /// Measured GPU pass duration in milliseconds (hardware timestamp when supported, otherwise
    /// host submit-to-readback elapsed time).
    pub gpu_time_ms: Option<f64>,
    /// `true` when `gpu_time_ms` came from hardware `TIMESTAMP_QUERY` counters.
    pub used_timestamps: bool,
}

struct WindowBuffers {
    capacity_cells: usize,
    heights_a: wgpu::Buffer,
    heights_b: wgpu::Buffer,
    cell_meta: wgpu::Buffer,
    readback_heights: wgpu::Buffer,
    laws_capacity: usize,
    laws: wgpu::Buffer,
    bind_a_to_b: wgpu::BindGroup,
    bind_b_to_a: wgpu::BindGroup,
}

/// Reusable GPU compute runner for local-window sand slump relaxation.
pub struct GpuSandSlump {
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline: wgpu::ComputePipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    uniform_stride: u32,
    params_buf: wgpu::Buffer,
    pass_moved_buf: wgpu::Buffer,
    pass_moved_readback: wgpu::Buffer,
    timestamps_supported: bool,
    timestamp_period_ns: f64,
    query_set: Option<wgpu::QuerySet>,
    timestamp_resolve: Option<wgpu::Buffer>,
    timestamp_readback: Option<wgpu::Buffer>,
    window: Option<WindowBuffers>,
    adapter_name: String,
}

impl std::fmt::Debug for GpuSandSlump {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GpuSandSlump")
            .field("adapter_name", &self.adapter_name)
            .field("timestamps_supported", &self.timestamps_supported)
            .finish()
    }
}

impl GpuSandSlump {
    /// Builds the compute pipeline and reusable parameter/flag buffers on `device` and `queue`.
    #[must_use]
    pub fn new(device: &wgpu::Device, queue: &wgpu::Queue) -> Self {
        Self::new_with_name(device, queue, "wgpu")
    }

    /// Builds the compute runner from a [`RenderDevice`].
    #[must_use]
    pub fn from_render_device(dev: &RenderDevice) -> Self {
        let name = dev.adapter.get_info().name;
        Self::new_with_name(&dev.device, &dev.queue, &name)
    }

    /// Opens a standalone headless GPU compute runner on the shared [`RenderDevice`] (honoring
    /// `REGIA_GPU_*` adapter selection and hardware `TIMESTAMP_QUERY` counters when supported).
    ///
    /// # Errors
    ///
    /// Returns an error string when no compatible GPU adapter or device can be opened.
    pub fn try_headless() -> Result<Self, String> {
        let dev = RenderDevice::shared_headless().map_err(|err| err.to_string())?;
        Ok(Self::from_render_device(&dev))
    }

    fn new_with_name(device: &wgpu::Device, queue: &wgpu::Queue, adapter_name: &str) -> Self {
        let tracked = regia_render::TrackedDevice::observe(device);
        let module = tracked.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("sand_slump.wgsl"),
            source: regia_render::wgsl_source(SAND_SLUMP_WGSL),
        });
        let bind_group_layout = tracked.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("sand slump bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: true,
                        min_binding_size: wgpu::BufferSize::new(
                            std::mem::size_of::<SandSlumpParamsGpu>() as u64
                        ),
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: true },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: false },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: true },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: true },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 5,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: false },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        let pipeline_layout = tracked.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("sand slump layout"),
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
        });
        let pipeline = tracked.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("sand slump compute"),
            layout: Some(&pipeline_layout),
            module: &module,
            entry_point: Some("sand_slump_step"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            cache: regia_render::pipeline_cache::cache_for(&tracked).as_deref(),
        });

        let align = device.limits().min_uniform_buffer_offset_alignment.max(64);
        let params_size = std::mem::size_of::<SandSlumpParamsGpu>() as u32;
        let uniform_stride = params_size.div_ceil(align) * align;
        let params_bytes = u64::from(uniform_stride) * u64::from(MAX_SLUMP_ITERATIONS);
        let params_buf = tracked.create_buffer(&wgpu::BufferDescriptor {
            label: Some("sand slump params"),
            size: params_bytes,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let flag_bytes = u64::from(MAX_SLUMP_ITERATIONS) * 4;
        let pass_moved_buf = tracked.create_buffer(&wgpu::BufferDescriptor {
            label: Some("sand slump moved"),
            size: flag_bytes,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let pass_moved_readback = tracked.create_buffer(&wgpu::BufferDescriptor {
            label: Some("sand slump moved readback"),
            size: flag_bytes,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let timestamps_supported = device.features().contains(wgpu::Features::TIMESTAMP_QUERY);
        let timestamp_period_ns = f64::from(queue.get_timestamp_period());
        let (query_set, timestamp_resolve, timestamp_readback) = if timestamps_supported {
            let qs = device.create_query_set(&wgpu::QuerySetDescriptor {
                label: Some("sand slump timestamps"),
                ty: wgpu::QueryType::Timestamp,
                count: 2,
            });
            let resolve = tracked.create_buffer(&wgpu::BufferDescriptor {
                label: Some("sand slump ts resolve"),
                size: 16,
                usage: wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: false,
            });
            let readback = tracked.create_buffer(&wgpu::BufferDescriptor {
                label: Some("sand slump ts readback"),
                size: 16,
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            (Some(qs), Some(resolve), Some(readback))
        } else {
            (None, None, None)
        };

        Self {
            device: device.clone(),
            queue: queue.clone(),
            pipeline,
            bind_group_layout,
            uniform_stride,
            params_buf,
            pass_moved_buf,
            pass_moved_readback,
            timestamps_supported,
            timestamp_period_ns,
            query_set,
            timestamp_resolve,
            timestamp_readback,
            window: None,
            adapter_name: adapter_name.to_owned(),
        }
    }

    /// Name of the adapter backing this compute runner.
    #[must_use]
    pub fn adapter_name(&self) -> &str {
        &self.adapter_name
    }

    /// Whether hardware `TIMESTAMP_QUERY` counters are enabled on this device.
    #[must_use]
    pub fn timestamps_supported(&self) -> bool {
        self.timestamps_supported
    }

    fn ensure_window_buffers(&mut self, cells: usize, law_count: usize) {
        let need_alloc = match &self.window {
            Some(bufs) => bufs.capacity_cells < cells || bufs.laws_capacity < law_count,
            None => true,
        };
        if !need_alloc {
            return;
        }
        let capacity_cells = cells.max(64).next_power_of_two();
        let laws_capacity = law_count.max(16).next_power_of_two();
        let cell_bytes = (capacity_cells * 4) as u64;
        let law_bytes = (laws_capacity * std::mem::size_of::<SandLawGpu>()) as u64;
        let tracked = regia_render::TrackedDevice::observe(&self.device);

        let heights_a = tracked.create_buffer(&wgpu::BufferDescriptor {
            label: Some("sand slump heights a"),
            size: cell_bytes,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let heights_b = tracked.create_buffer(&wgpu::BufferDescriptor {
            label: Some("sand slump heights b"),
            size: cell_bytes,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let cell_meta = tracked.create_buffer(&wgpu::BufferDescriptor {
            label: Some("sand slump cell meta"),
            size: cell_bytes,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let readback_heights = tracked.create_buffer(&wgpu::BufferDescriptor {
            label: Some("sand slump heights readback"),
            size: cell_bytes,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let laws = tracked.create_buffer(&wgpu::BufferDescriptor {
            label: Some("sand slump laws"),
            size: law_bytes,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let params_binding_size = wgpu::BufferSize::new(std::mem::size_of::<SandSlumpParamsGpu>() as u64);
        let make_bg = |label: &str, h_in: &wgpu::Buffer, h_out: &wgpu::Buffer| {
            self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some(label),
                layout: &self.bind_group_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                            buffer: &self.params_buf,
                            offset: 0,
                            size: params_binding_size,
                        }),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: h_in.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: h_out.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: cell_meta.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 4,
                        resource: laws.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 5,
                        resource: self.pass_moved_buf.as_entire_binding(),
                    },
                ],
            })
        };
        let bind_a_to_b = make_bg("sand slump a->b", &heights_a, &heights_b);
        let bind_b_to_a = make_bg("sand slump b->a", &heights_b, &heights_a);

        self.window = Some(WindowBuffers {
            capacity_cells,
            heights_a,
            heights_b,
            cell_meta,
            readback_heights,
            laws_capacity,
            laws,
            bind_a_to_b,
            bind_b_to_a,
        });
    }

    /// Runs `req.iterations` Jacobi relaxation passes on the GPU over `req.heights`, writing back
    /// the bit-identical integer-millimeter heights.
    ///
    /// # Errors
    ///
    /// Returns an error string when GPU buffer readback fails.
    #[tracing::instrument(skip_all, target = "regia_terrain")]
    pub fn relax(
        &mut self,
        req: SandRelaxRequest<'_>,
        material_ids: &[u8],
        laws: &[SandLawQ],
    ) -> Result<SandSlumpGpuResult, String> {
        let width = req.width;
        let height = req.height;
        let n = (width as usize).saturating_mul(height as usize);
        let buffers_ok = req.heights.len() == n && req.live.len() == n && width >= 2 && height >= 2;
        let moisture_ok = req.moisture_milli.is_empty() || req.moisture_milli.len() == n;
        let mats_ok = material_ids.is_empty() || material_ids.len() == n;
        if !buffers_ok || !moisture_ok || !mats_ok || req.iterations == 0 {
            return Ok(SandSlumpGpuResult::default());
        }

        let original = req.heights.to_vec();
        let sum_before: i64 = req.heights.iter().fold(0i64, |acc, h| acc + i64::from(*h));
        let rate_q16 = req.rate_q16.min(MAX_STABLE_RATE_Q16);
        let spacing_x = req.spacing_x_mm.max(1);
        let spacing_z = req.spacing_z_mm.max(1);
        let rate_x_q16 = axis_rate_q16(rate_q16, spacing_x, spacing_z);
        let rate_z_q16 = axis_rate_q16(rate_q16, spacing_z, spacing_x);
        let min_mm = req.min_mm.min(req.max_mm);
        let max_mm = req.min_mm.max(req.max_mm);

        let law_entries: Vec<SandLawGpu> = if laws.is_empty() || material_ids.is_empty() {
            vec![SandLawGpu::from(req.law)]
        } else {
            laws.iter().copied().map(SandLawGpu::from).collect()
        };
        let law_count = law_entries.len() as u32;

        let use_mask = req.moisture_milli.len() == n;
        let use_mats = !laws.is_empty() && material_ids.len() == n;
        let uniform_m = u32::from(req.uniform_moisture_milli.min(MOISTURE_MILLI_MAX));
        let mut cell_meta = Vec::with_capacity(n);
        for (i, &live) in req.live.iter().enumerate().take(n) {
            let live_bit = u32::from(live != 0);
            let m = if use_mask {
                u32::from(req.moisture_milli[i].min(MOISTURE_MILLI_MAX))
            } else {
                uniform_m
            };
            let mat = if use_mats {
                u32::from(material_ids[i])
            } else {
                0u32
            };
            cell_meta.push(live_bit | (m << 8) | (mat << 20));
        }

        self.ensure_window_buffers(n, law_entries.len());

        let mut remaining = req.iterations;
        let mut total_iterations_run = 0u32;
        let mut total_gpu_ms = 0.0f64;
        let mut used_timestamps = false;

        // Process in chunks of at most MAX_SLUMP_ITERATIONS passes per command encoder.
        while remaining > 0 {
            let batch = remaining.min(MAX_SLUMP_ITERATIONS);
            let batch_result = match self.dispatch_batch(
                req.heights,
                &BatchDispatch {
                    cell_meta: &cell_meta,
                    law_entries: &law_entries,
                    width,
                    height,
                    spacing_x,
                    spacing_z,
                    rate_x_q16,
                    rate_z_q16,
                    min_mm,
                    max_mm,
                    law_count,
                    batch,
                },
            ) {
                Ok(result) => result,
                Err(err) => {
                    // The caller falls back to the CPU rules, which must start from the heights
                    // of the request and not from the batches that finished.
                    req.heights.copy_from_slice(&original);
                    return Err(err);
                }
            };
            total_iterations_run = total_iterations_run.saturating_add(batch_result.iterations_run);
            if let Some(ms) = batch_result.gpu_time_ms {
                total_gpu_ms += ms;
                if batch_result.used_timestamps {
                    used_timestamps = true;
                }
            }
            if batch_result.settled {
                break;
            }
            remaining -= batch;
        }

        let samples_moved = req
            .heights
            .iter()
            .zip(original.iter())
            .filter(|(now, was)| now != was)
            .count() as u32;
        let sum_after: i64 = req.heights.iter().fold(0i64, |acc, h| acc + i64::from(*h));
        let max_axis_drop_mm = max_live_axis_drop(req.heights, width, height, req.live);

        Ok(SandSlumpGpuResult {
            stats: SandSlumpStats {
                samples_moved,
                mass_error_mm: sum_after - sum_before,
                max_axis_drop_mm,
                iterations_run: total_iterations_run,
            },
            gpu_time_ms: Some(total_gpu_ms),
            used_timestamps,
        })
    }

    fn dispatch_batch(
        &mut self,
        heights: &mut [i32],
        dispatch: &BatchDispatch<'_>,
    ) -> Result<BatchOutcome, String> {
        let BatchDispatch {
            cell_meta,
            law_entries,
            width,
            height,
            spacing_x,
            spacing_z,
            rate_x_q16,
            rate_z_q16,
            min_mm,
            max_mm,
            law_count,
            batch,
        } = *dispatch;
        let bufs = self
            .window
            .as_ref()
            .ok_or_else(|| "window buffers not initialized".to_owned())?;
        let n = heights.len();
        let height_bytes = (n * 4) as u64;
        let flag_bytes = u64::from(batch) * 4;

        self.queue
            .write_buffer(&bufs.heights_a, 0, bytemuck::cast_slice(heights));
        self.queue
            .write_buffer(&bufs.cell_meta, 0, bytemuck::cast_slice(cell_meta));
        self.queue
            .write_buffer(&bufs.laws, 0, bytemuck::cast_slice(law_entries));
        let zero_flags = vec![0u32; batch as usize];
        self.queue
            .write_buffer(&self.pass_moved_buf, 0, bytemuck::cast_slice(&zero_flags));

        let stride = self.uniform_stride as usize;
        let mut uniform_blob = vec![0u8; stride * batch as usize];
        for pass_index in 0..batch {
            let p = SandSlumpParamsGpu {
                width,
                height,
                spacing_x_mm: spacing_x,
                spacing_z_mm: spacing_z,
                rate_x_q16,
                min_mm,
                max_mm,
                pass_index,
                law_count,
                rate_z_q16,
                _pad0: 0,
                _pad1: 0,
            };
            let dst = pass_index as usize * stride;
            let bytes = bytemuck::bytes_of(&p);
            uniform_blob[dst..dst + bytes.len()].copy_from_slice(bytes);
        }
        self.queue.write_buffer(&self.params_buf, 0, &uniform_blob);

        let wg_x = width.div_ceil(8);
        let wg_y = height.div_ceil(8);
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("sand slump batch"),
            });

        for pass_index in 0..batch {
            let timestamp_writes = self.query_set.as_ref().and_then(|qs| {
                let begin = (pass_index == 0).then_some(0);
                let end = (pass_index + 1 == batch).then_some(1);
                if begin.is_some() || end.is_some() {
                    Some(wgpu::ComputePassTimestampWrites {
                        query_set: qs,
                        beginning_of_pass_write_index: begin,
                        end_of_pass_write_index: end,
                    })
                } else {
                    None
                }
            });
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("sand slump pass"),
                timestamp_writes,
            });
            pass.set_pipeline(&self.pipeline);
            let bg = if pass_index.is_multiple_of(2) {
                &bufs.bind_a_to_b
            } else {
                &bufs.bind_b_to_a
            };
            let dynamic_offset = pass_index * self.uniform_stride;
            pass.set_bind_group(0, bg, &[dynamic_offset]);
            pass.dispatch_workgroups(wg_x, wg_y, 1);
        }

        let final_buf = if batch.is_multiple_of(2) {
            &bufs.heights_a
        } else {
            &bufs.heights_b
        };
        encoder.copy_buffer_to_buffer(final_buf, 0, &bufs.readback_heights, 0, height_bytes);
        encoder.copy_buffer_to_buffer(&self.pass_moved_buf, 0, &self.pass_moved_readback, 0, flag_bytes);
        if let (Some(qs), Some(resolve), Some(ts_read)) =
            (&self.query_set, &self.timestamp_resolve, &self.timestamp_readback)
        {
            encoder.resolve_query_set(qs, 0..2, resolve, 0);
            encoder.copy_buffer_to_buffer(resolve, 0, ts_read, 0, 16);
        }

        let submitted = Instant::now();
        self.queue.submit([encoder.finish()]);

        let (tx_h, rx_h) = std::sync::mpsc::channel();
        bufs.readback_heights
            .slice(0..height_bytes)
            .map_async(wgpu::MapMode::Read, move |res| {
                let _ = tx_h.send(res);
            });
        let (tx_f, rx_f) = std::sync::mpsc::channel();
        self.pass_moved_readback
            .slice(0..flag_bytes)
            .map_async(wgpu::MapMode::Read, move |res| {
                let _ = tx_f.send(res);
            });
        let rx_ts = self.timestamp_readback.as_ref().map(|ts_buf| {
            let (tx_t, rx_t) = std::sync::mpsc::channel();
            ts_buf.slice(0..16).map_async(wgpu::MapMode::Read, move |res| {
                let _ = tx_t.send(res);
            });
            rx_t
        });

        self.device
            .poll(wgpu::PollType::wait_indefinitely())
            .map_err(|err| err.to_string())?;
        let wall_ms = submitted.elapsed().as_secs_f64() * 1000.0;

        rx_h.recv()
            .map_err(|err| err.to_string())?
            .map_err(|err| err.to_string())?;
        rx_f.recv()
            .map_err(|err| err.to_string())?
            .map_err(|err| err.to_string())?;

        {
            let h_view = bufs
                .readback_heights
                .slice(0..height_bytes)
                .get_mapped_range()
                .map_err(|err| err.to_string())?;
            let out_i32: &[i32] = bytemuck::cast_slice(&h_view);
            heights.copy_from_slice(out_i32);
        }
        bufs.readback_heights.unmap();

        let (iterations_run, settled) = {
            let f_view = self
                .pass_moved_readback
                .slice(0..flag_bytes)
                .get_mapped_range()
                .map_err(|err| err.to_string())?;
            let flags: &[u32] = bytemuck::cast_slice(&f_view);
            match flags.iter().position(|&moved| moved == 0) {
                Some(zero_idx) => (zero_idx as u32 + 1, true),
                None => (batch, false),
            }
        };
        self.pass_moved_readback.unmap();

        let mut gpu_time_ms = Some(wall_ms);
        let mut used_timestamps = false;
        if let (Some(rx_t), Some(ts_buf)) = (rx_ts, &self.timestamp_readback) {
            rx_t.recv()
                .map_err(|err| err.to_string())?
                .map_err(|err| err.to_string())?;
            let ts_view = ts_buf
                .slice(0..16)
                .get_mapped_range()
                .map_err(|err| err.to_string())?;
            let ticks: &[u64] = bytemuck::cast_slice(&ts_view);
            if ticks.len() == 2 && ticks[1] >= ticks[0] && self.timestamp_period_ns > 0.0 {
                let delta_ns = (ticks[1] - ticks[0]) as f64 * self.timestamp_period_ns;
                gpu_time_ms = Some(delta_ns * 1.0e-6);
                used_timestamps = true;
            }
            drop(ts_view);
            ts_buf.unmap();
        }

        Ok(BatchOutcome {
            iterations_run,
            settled,
            gpu_time_ms,
            used_timestamps,
        })
    }
}

struct BatchDispatch<'a> {
    cell_meta: &'a [u32],
    law_entries: &'a [SandLawGpu],
    width: u32,
    height: u32,
    spacing_x: i32,
    spacing_z: i32,
    rate_x_q16: u32,
    rate_z_q16: u32,
    min_mm: i32,
    max_mm: i32,
    law_count: u32,
    batch: u32,
}

struct BatchOutcome {
    iterations_run: u32,
    settled: bool,
    gpu_time_ms: Option<f64>,
    used_timestamps: bool,
}

/// Shared ECS resource handle wrapping [`GpuSandSlump`].
///
/// Inserting this resource enables GPU compute sand slumping inside [`crate::TerrainPlugin`] and
/// [`crate::commit_terrain_deformation`]. Without it, both fall back automatically to the
/// bit-identical CPU reference solver.
#[derive(Resource, Clone, Debug)]
pub struct GpuSandSlumpHandle(Arc<Mutex<GpuSandSlump>>);

impl GpuSandSlumpHandle {
    /// Wraps a [`GpuSandSlump`] runner in a thread-safe resource handle.
    #[must_use]
    pub fn new(runner: GpuSandSlump) -> Self {
        Self(Arc::new(Mutex::new(runner)))
    }

    /// Creates a handle directly from a [`RenderDevice`].
    #[must_use]
    pub fn from_render_device(dev: &RenderDevice) -> Self {
        Self::new(GpuSandSlump::from_render_device(dev))
    }

    /// Locks the underlying runner (recovers from poison so a prior test failure never deadlocks).
    pub fn lock(&self) -> MutexGuard<'_, GpuSandSlump> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
