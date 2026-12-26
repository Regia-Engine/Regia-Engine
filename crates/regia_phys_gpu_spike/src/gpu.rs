// SPDX-License-Identifier: MPL-2.0
//! wgpu LBVH. Morton codes and the pair walk are in `lbvh.wgsl`. The sort is
//! `regia_vfx`'s radix sort (FidelityFX Parallel Sort), called, not reimplemented.
//!
//! Stage times do not include pair readback. Timestamps need `TIMESTAMP_QUERY` and
//! `TIMESTAMP_QUERY_INSIDE_PASSES`. Otherwise each stage is a separate submit and the
//! host clock covers submit plus poll.

use std::sync::mpsc;

use regia_render::RenderDevice;
use regia_vfx::GpuTimer;
use regia_vfx::gpu::radix_sort::{GpuRadixSort, RadixSortTarget};
use wgpu::util::DeviceExt;

use crate::scene::{DebrisBody, center_bounds, integrate_centers};

/// Stage names, in the same order as [`StageTimes::ms`].
pub const STAGE_NAMES: [&str; 5] = ["morton", "sort", "build", "refit", "pairs"];

const WORKGROUP: u32 = 64;
/// One dispatch per tree level. Scattered scenes stay near 25; a deeper tree sets the refit flag.
const REFIT_ROUNDS: u32 = 64;
/// `5 * n` has to fit in `u32` (node buffer: `5n - 3` i32s).
const MAX_BODIES: u32 = u32::MAX / 5;

/// Where a stage time came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimingSource {
    /// Begin and end timestamps on each compute pass.
    GpuTimestamp,
    /// Host clock around that stage's submit and poll.
    CpuElapsed,
}

/// Milliseconds for one broadphase, readback excluded.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StageTimes {
    /// Morton, sort, build, refit, pairs.
    pub ms: [f32; 5],
    /// Clock that produced [`Self::ms`].
    pub source: TimingSource,
}

/// Pairs and stage times from one dispatch of a [`Prepared`] scene.
#[derive(Clone, Debug, PartialEq)]
pub struct Execution {
    /// Overlapping body indices `(lo, hi)`, sorted.
    pub pairs: Vec<(u32, u32)>,
    /// The private stack of 128 could not hold a subtree.
    pub stack_overflow: bool,
    /// The pair buffer (`16` slots per body, at least 64) filled up.
    pub pair_overflow: bool,
    /// The root box was still unset after the level dispatches (`REFIT_ROUNDS`).
    pub refit_incomplete: bool,
    /// Per-stage times. Not a wall-clock budget.
    pub stages: StageTimes,
}

/// A GPU failure while opening the device, allocating, or reading results back.
#[derive(Debug)]
pub struct SpikeError {
    /// What failed, for the bench log.
    pub message: String,
}

impl SpikeError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for SpikeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SpikeError {}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct GpuBody {
    center: [f32; 4],
    extent: [f32; 4],
    velocity: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct GpuParams {
    n: u32,
    max_pairs: u32,
    count_index: u32,
    n_internal: u32,
    scene_min: [f32; 4],
    scene_max: [f32; 4],
    dt: [f32; 4],
}

const _: () = assert!(std::mem::size_of::<GpuBody>() == 48);
const _: () = assert!(std::mem::size_of::<GpuParams>() == 64);

struct Pipes {
    morton: wgpu::ComputePipeline,
    clear_nodes: wgpu::ComputePipeline,
    build: wgpu::ComputePipeline,
    find_root: wgpu::ComputePipeline,
    clear_refit: wgpu::ComputePipeline,
    refit: wgpu::ComputePipeline,
    clear_pairs: wgpu::ComputePipeline,
    traverse: wgpu::ComputePipeline,
}

/// Pipelines and the device. Build it once, then [`GpuBroadphase::prepare`] per scene.
pub struct GpuBroadphase {
    render: RenderDevice,
    bind_layout: wgpu::BindGroupLayout,
    pipes: Pipes,
    timer: Option<GpuTimer>,
    timing: TimingSource,
}

/// Buffers for one body list. Dispatch it again with [`GpuBroadphase::execute`].
///
/// The shader integrates from the uploaded centers every dispatch and does not write them
/// back, so repeated executes are the same step.
pub struct Prepared {
    bind: wgpu::BindGroup,
    sort: GpuRadixSort,
    pair_out: wgpu::Buffer,
    pair_meta: wgpu::Buffer,
    n: u32,
    n_internal: u32,
    max_pairs: u32,
    node_threads: u32,
}

impl GpuBroadphase {
    /// Open a headless device and compile the LBVH pipelines.
    ///
    /// # Errors
    ///
    /// No adapter, a shader that fails validation, or a device that cannot be created.
    pub fn open() -> Result<Self, SpikeError> {
        let render = RenderDevice::headless().map_err(|err| SpikeError::new(err.to_string()))?;
        let device = &render.device;
        let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("lbvh"),
            source: wgpu::ShaderSource::Wgsl(include_str!("lbvh.wgsl").into()),
        });
        let bind_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("lbvh bindings"),
            entries: &[
                uniform_entry(0),
                storage_entry(1, true),
                storage_entry(2, false),
                storage_entry(3, false),
                storage_entry(4, false),
                storage_entry(5, false),
                storage_entry(6, false),
                storage_entry(7, false),
                storage_entry(8, false),
            ],
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("lbvh layout"),
            bind_group_layouts: &[Some(&bind_layout)],
            immediate_size: 0,
        });
        let pipe = |entry: &str| {
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(entry),
                layout: Some(&layout),
                module: &module,
                entry_point: Some(entry),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                cache: None,
            })
        };
        let pipes = Pipes {
            morton: pipe("morton"),
            clear_nodes: pipe("clear_nodes"),
            build: pipe("build"),
            find_root: pipe("find_root"),
            clear_refit: pipe("clear_refit"),
            refit: pipe("refit"),
            clear_pairs: pipe("clear_pairs"),
            traverse: pipe("traverse"),
        };
        pop_scope(scope)?;
        let features = device.features();
        let stamps = features.contains(wgpu::Features::TIMESTAMP_QUERY)
            && features.contains(wgpu::Features::TIMESTAMP_QUERY_INSIDE_PASSES);
        let timer = if stamps { GpuTimer::new(device, 10) } else { None };
        let timing = if timer.is_some() {
            TimingSource::GpuTimestamp
        } else {
            TimingSource::CpuElapsed
        };
        Ok(Self {
            render,
            bind_layout,
            pipes,
            timer,
            timing,
        })
    }

    /// Adapter name, backend, device type, and driver. No driver query outside wgpu.
    #[must_use]
    pub fn adapter_line(&self) -> String {
        let info = self.render.adapter.get_info();
        format!(
            "{} backend={:?} type={:?} driver={} {}",
            info.name, info.backend, info.device_type, info.driver, info.driver_info
        )
    }

    /// How [`RenderDevice::headless`] chose the adapter (`REGIA_GPU_INDEX` / `REGIA_GPU_NAME`).
    #[must_use]
    pub fn selection_line(&self) -> String {
        format!("{:?}", self.render.adapter_selection())
    }

    /// The clock [`Self::execute`] will use on this device.
    #[must_use]
    pub fn timing_source(&self) -> TimingSource {
        self.timing
    }

    /// Upload `bodies` and allocate the scratch for one integration step of length `dt`.
    ///
    /// # Errors
    ///
    /// The list does not fit a 30-bit leaf, or a buffer exceeds a device limit.
    pub fn prepare(&self, bodies: &[DebrisBody], dt: f32) -> Result<Prepared, SpikeError> {
        let Ok(n) = u32::try_from(bodies.len()) else {
            return Err(SpikeError::new("body count does not fit u32"));
        };
        if n > MAX_BODIES {
            return Err(SpikeError::new("body count exceeds the LBVH node-buffer cap"));
        }
        let n_internal = if n >= 2 { n - 1 } else { 0 };
        let max_pairs = n.saturating_mul(16).max(64);
        let node_threads = if n == 0 {
            0
        } else {
            n.saturating_mul(5).saturating_sub(3)
        };
        let device = &self.render.device;
        let limits = device.limits();
        let storage_limit = limits.max_storage_buffer_binding_size;
        let buffer_limit = limits.max_buffer_size;
        let pair_bytes = u64::from(max_pairs) * 8;
        let node_bytes = u64::from(node_threads.max(4)) * 4;
        let aabb_count = if n < 2 { n.max(1) } else { n.saturating_add(n - 1) };
        let aabb_bytes = u64::from(aabb_count) * 32;
        let body_bytes = u64::from(n.max(1)) * 48;
        for (size, what) in [
            (pair_bytes, "pair buffer"),
            (node_bytes, "node buffer"),
            (aabb_bytes, "aabb buffer"),
            (body_bytes, "body buffer"),
        ] {
            if size > storage_limit || size > buffer_limit {
                return Err(SpikeError::new(format!(
                    "{what} is {size} bytes, above storage {storage_limit} or buffer {buffer_limit}"
                )));
            }
        }
        let widest = groups(node_threads).max(groups(n.max(1)));
        if widest > limits.max_compute_workgroups_per_dimension {
            return Err(SpikeError::new(format!(
                "dispatch {widest} exceeds max_compute_workgroups_per_dimension {}",
                limits.max_compute_workgroups_per_dimension
            )));
        }
        self.finish_prepare(bodies, dt, n, n_internal, max_pairs, node_threads)
    }

    fn finish_prepare(
        &self,
        bodies: &[DebrisBody],
        dt: f32,
        n: u32,
        n_internal: u32,
        max_pairs: u32,
        node_threads: u32,
    ) -> Result<Prepared, SpikeError> {
        let mut moved = bodies.to_vec();
        integrate_centers(&mut moved, dt);
        let (lo, hi) = center_bounds(&moved);
        let params = GpuParams {
            n,
            max_pairs,
            count_index: 0,
            n_internal,
            scene_min: [lo[0], lo[1], lo[2], 0.0],
            scene_max: [hi[0], hi[1], hi[2], 0.0],
            dt: [dt, 0.0, 0.0, 0.0],
        };
        let gpu_bodies: Vec<GpuBody> = bodies
            .iter()
            .map(|body| {
                let kind = if body.kind == 0 { 0.0 } else { 1.0 };
                GpuBody {
                    center: [body.center[0], body.center[1], body.center[2], kind],
                    extent: [body.extent[0], body.extent[1], body.extent[2], 0.0],
                    velocity: [body.velocity[0], body.velocity[1], body.velocity[2], 0.0],
                }
            })
            .collect();
        let device = &self.render.device;
        let params_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("lbvh params"),
            contents: bytemuck::bytes_of(&params),
            usage: wgpu::BufferUsages::UNIFORM,
        });
        let bodies_buf = if gpu_bodies.is_empty() {
            // One `Body` is 48 bytes. A shorter binding fails validation even when n is 0.
            storage(device, "lbvh bodies", 48, wgpu::BufferUsages::empty())
        } else {
            device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("lbvh bodies"),
                contents: bytemuck::cast_slice(&gpu_bodies),
                usage: wgpu::BufferUsages::STORAGE,
            })
        };
        let pairs = storage(
            device,
            "lbvh pairs",
            u64::from(n.max(1)) * 8,
            wgpu::BufferUsages::empty(),
        );
        let counters = storage(device, "lbvh counters", 256, wgpu::BufferUsages::empty());
        let nodes = storage(
            device,
            "lbvh nodes",
            u64::from(node_threads.max(4)) * 4,
            wgpu::BufferUsages::empty(),
        );
        let aabb_count = if n < 2 { n.max(1) } else { n + n.saturating_sub(1) };
        let aabbs = storage(
            device,
            "lbvh aabbs",
            u64::from(aabb_count) * 32,
            wgpu::BufferUsages::empty(),
        );
        let refit_counts = storage(
            device,
            "lbvh refit",
            u64::from(n_internal.max(1)) * 4,
            wgpu::BufferUsages::empty(),
        );
        let pair_out = storage(
            device,
            "lbvh pair out",
            u64::from(max_pairs) * 8,
            wgpu::BufferUsages::COPY_SRC,
        );
        let pair_meta = storage(device, "lbvh pair meta", 16, wgpu::BufferUsages::COPY_SRC);
        let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("lbvh bind"),
            layout: &self.bind_layout,
            entries: &[
                bind(0, &params_buf),
                bind(1, &bodies_buf),
                bind(2, &pairs),
                bind(3, &counters),
                bind(4, &nodes),
                bind(5, &aabbs),
                bind(6, &refit_counts),
                bind(7, &pair_out),
                bind(8, &pair_meta),
            ],
        });
        let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let sort = GpuRadixSort::new(
            device,
            &RadixSortTarget {
                pairs: &pairs,
                base: 0,
                max_keys: n.max(1),
                counters: &counters,
                count_index: 0,
                key_bits: 30,
            },
        );
        pop_scope(scope)?;
        Ok(Prepared {
            bind,
            sort,
            pair_out,
            pair_meta,
            n,
            n_internal,
            max_pairs,
            node_threads,
        })
    }

    /// One broadphase. Safe to call again on the same [`Prepared`] value.
    ///
    /// # Errors
    ///
    /// The device poll failed, or a readback was the wrong size.
    pub fn execute(&self, prepared: &Prepared) -> Result<Execution, SpikeError> {
        let stages = match self.timing {
            TimingSource::GpuTimestamp => self.time_gpu(prepared)?,
            TimingSource::CpuElapsed => self.time_cpu(prepared)?,
        };
        let read = self.read_pairs(prepared)?;
        Ok(Execution {
            pairs: read.pairs,
            stack_overflow: read.stack_overflow,
            pair_overflow: read.pair_overflow,
            refit_incomplete: read.refit_incomplete,
            stages,
        })
    }

    fn time_gpu(&self, prepared: &Prepared) -> Result<StageTimes, SpikeError> {
        let Some(timer) = self.timer.as_ref() else {
            return Err(SpikeError::new("timestamp timer missing"));
        };
        let device = &self.render.device;
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("lbvh timestamp"),
        });
        for stage in 0..5u32 {
            self.record_stage(&mut encoder, prepared, stage, Some(stage * 2));
        }
        timer.resolve(&mut encoder, 10);
        submit(device, &self.render.queue, encoder)?;
        let ms = timer
            .read_ms(device, &self.render.queue)
            .ok_or_else(|| SpikeError::new("timestamp read failed"))?;
        if ms.len() != 5 {
            return Err(SpikeError::new(format!(
                "timestamp read returned {} stages",
                ms.len()
            )));
        }
        Ok(StageTimes {
            ms: [ms[0], ms[1], ms[2], ms[3], ms[4]],
            source: TimingSource::GpuTimestamp,
        })
    }

    fn time_cpu(&self, prepared: &Prepared) -> Result<StageTimes, SpikeError> {
        let mut ms = [0.0; 5];
        for stage in 0..5u32 {
            let device = &self.render.device;
            let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("lbvh cpu time"),
            });
            self.record_stage(&mut encoder, prepared, stage, None);
            let start = std::time::Instant::now();
            submit(device, &self.render.queue, encoder)?;
            ms[stage as usize] = start.elapsed().as_secs_f32() * 1_000.0;
        }
        Ok(StageTimes {
            ms,
            source: TimingSource::CpuElapsed,
        })
    }

    fn record_stage(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        prepared: &Prepared,
        stage: u32,
        stamp: Option<u32>,
    ) {
        let label = STAGE_NAMES.get(stage as usize).copied().unwrap_or("lbvh");
        let timestamp_writes = match (stamp, self.timer.as_ref()) {
            (Some(slot), Some(timer)) => Some(wgpu::ComputePassTimestampWrites {
                query_set: timer.query_set(),
                beginning_of_pass_write_index: Some(slot),
                end_of_pass_write_index: Some(slot + 1),
            }),
            _ => None,
        };
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some(label),
            timestamp_writes,
        });
        let bind = &prepared.bind;
        match stage {
            0 => dispatch(&mut pass, &self.pipes.morton, bind, prepared.n.max(1)),
            1 => prepared.sort.record(&mut pass),
            2 => {
                dispatch(
                    &mut pass,
                    &self.pipes.clear_nodes,
                    bind,
                    prepared.node_threads.max(1),
                );
                dispatch(&mut pass, &self.pipes.build, bind, prepared.n_internal.max(1));
                dispatch(&mut pass, &self.pipes.find_root, bind, prepared.n_internal.max(1));
            }
            3 => {
                dispatch(
                    &mut pass,
                    &self.pipes.clear_refit,
                    bind,
                    prepared.n_internal.max(1),
                );
                for _ in 0..REFIT_ROUNDS {
                    dispatch(&mut pass, &self.pipes.refit, bind, prepared.n_internal.max(1));
                }
            }
            _ => {
                dispatch(&mut pass, &self.pipes.clear_pairs, bind, 1);
                dispatch(&mut pass, &self.pipes.traverse, bind, prepared.n.max(1));
            }
        }
    }

    fn read_pairs(&self, prepared: &Prepared) -> Result<Readback, SpikeError> {
        let device = &self.render.device;
        let queue = &self.render.queue;
        let meta_bytes = copy_out(device, queue, &prepared.pair_meta, 8)?;
        let meta = words(&meta_bytes)?;
        let (count, flags) = match meta.as_slice() {
            [count, flags, ..] => (*count, *flags),
            _ => return Err(SpikeError::new("pair meta readback was short")),
        };
        let stored = count.min(prepared.max_pairs);
        let pair_bytes = u64::from(stored) * 8;
        let pair_words = if stored == 0 {
            Vec::new()
        } else {
            words(&copy_out(device, queue, &prepared.pair_out, pair_bytes)?)?
        };
        let (rows, _) = pair_words.as_chunks::<2>();
        let mut pairs: Vec<(u32, u32)> = rows.iter().map(|row| (row[0], row[1])).collect();
        pairs.sort_unstable();
        Ok(Readback {
            pairs,
            stack_overflow: (flags & 1) != 0,
            pair_overflow: (flags & 2) != 0,
            refit_incomplete: (flags & 4) != 0,
        })
    }
}

struct Readback {
    pairs: Vec<(u32, u32)>,
    stack_overflow: bool,
    pair_overflow: bool,
    refit_incomplete: bool,
}

fn groups(threads: u32) -> u32 {
    threads.div_ceil(WORKGROUP).max(1)
}

fn dispatch(
    pass: &mut wgpu::ComputePass<'_>,
    pipe: &wgpu::ComputePipeline,
    bind: &wgpu::BindGroup,
    threads: u32,
) {
    pass.set_pipeline(pipe);
    pass.set_bind_group(0, bind, &[]);
    pass.dispatch_workgroups(groups(threads), 1, 1);
}

fn uniform_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

fn storage_entry(binding: u32, read_only: bool) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Storage { read_only },
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

fn bind(binding: u32, buffer: &wgpu::Buffer) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: buffer.as_entire_binding(),
    }
}

fn storage(device: &wgpu::Device, label: &str, size: u64, extra: wgpu::BufferUsages) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size: size.max(16),
        usage: wgpu::BufferUsages::STORAGE | extra,
        mapped_at_creation: false,
    })
}

fn submit(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    encoder: wgpu::CommandEncoder,
) -> Result<(), SpikeError> {
    let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
    queue.submit([encoder.finish()]);
    wait(device)?;
    pop_scope(scope)
}

fn wait(device: &wgpu::Device) -> Result<(), SpikeError> {
    match device.poll(wgpu::PollType::wait_indefinitely()) {
        Ok(_status) => Ok(()),
        Err(err) => Err(SpikeError::new(err.to_string())),
    }
}

fn pop_scope(scope: wgpu::ErrorScopeGuard) -> Result<(), SpikeError> {
    match regia_core::tasks::block_on(scope.pop()) {
        None => Ok(()),
        Some(err) => Err(SpikeError::new(format!("gpu validation: {err}"))),
    }
}

fn copy_out(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    src: &wgpu::Buffer,
    size: u64,
) -> Result<Vec<u8>, SpikeError> {
    if size == 0 {
        return Ok(Vec::new());
    }
    let staging = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("lbvh readback"),
        size,
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("lbvh readback copy"),
    });
    encoder.copy_buffer_to_buffer(src, 0, &staging, 0, size);
    submit(device, queue, encoder)?;
    let (tx, rx) = mpsc::channel();
    staging
        .slice(..size)
        .map_async(wgpu::MapMode::Read, move |result| {
            let _ = tx.send(result);
        });
    wait(device)?;
    match rx.recv() {
        Ok(Ok(())) => {}
        Ok(Err(err)) => return Err(SpikeError::new(format!("map buffer: {err:?}"))),
        Err(err) => return Err(SpikeError::new(format!("map callback dropped: {err}"))),
    }
    let bytes = match staging.slice(..size).get_mapped_range() {
        Ok(range) => range.to_vec(),
        Err(err) => {
            staging.unmap();
            return Err(SpikeError::new(format!("mapped range: {err}")));
        }
    };
    staging.unmap();
    Ok(bytes)
}

fn words(bytes: &[u8]) -> Result<Vec<u32>, SpikeError> {
    let (chunks, rest) = bytes.as_chunks::<4>();
    if !rest.is_empty() {
        return Err(SpikeError::new("readback length is not a multiple of 4"));
    }
    Ok(chunks.iter().copied().map(u32::from_le_bytes).collect())
}
