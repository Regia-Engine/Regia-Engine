// SPDX-License-Identifier: MPL-2.0
//! Asynchronous GPU readback ring and optional GPU BT.709 I420 packing for real-time live capture
//! (ADR-15934).
//!
//! Unlike offline render-out or screenshots, live capture never blocks the render thread waiting
//! for a frame's GPU readback. Each captured frame is copied into the next free slot of a fixed
//! ring of `MAP_READ` staging buffers (`AsyncReadbackRing`), `map_async` is armed immediately after
//! submission, and prior completed slots are drained in FIFO order using a non-blocking
//! `PollType::Poll`. When every ring slot is still in flight on the GPU, the ring reports
//! [`EnqueueOutcome::RingFull`] instead of stalling so the live session keeps running and the drop
//! counter records the exact event.
//!
//! When capturing [`CapturePixelFormat::I420`] at a width divisible by 8 and an even height, a
//! small compute pass (`shaders/live_capture_i420.wgsl`) converts the copied RGBA8/BGRA8 bytes
//! directly on the GPU into tightly packed BT.709 limited-range 4:2:0 (2.67x smaller readback and
//! zero CPU color-space conversion). Non-multiple-of-8 even widths fall back transparently to
//! RGBA8 readback.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use bytemuck::{Pod, Zeroable};
use regia_app::prelude::*;

use crate::runtime::{ExtractedFrame, RuntimeRenderer, ViewTables, sync_view_tables};
use crate::{RenderDevice, WindowOverlay};

/// Minimum number of staging slots in an [`AsyncReadbackRing`].
pub const MIN_RING_DEPTH: usize = 2;
/// Default number of staging slots in an [`AsyncReadbackRing`].
pub const DEFAULT_RING_DEPTH: usize = 4;
/// Maximum number of staging slots in an [`AsyncReadbackRing`].
pub const MAX_RING_DEPTH: usize = 16;
/// Largest single pooled frame buffer kept in [`FrameBufferPool`] (64 MiB).
const MAX_POOLED_FRAME_BYTES: usize = 64 << 20;

const MAP_PENDING: u8 = 0;
const MAP_OK: u8 = 1;
const MAP_ERR: u8 = 2;

/// Pixel layout delivered by [`AsyncReadbackRing`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CapturePixelFormat {
    /// Planar 8-bit 4:2:0 YCbCr (BT.709 limited range, center-sited chroma: Y, then U, then V).
    #[default]
    I420,
    /// Tightly packed 8-bit sRGB RGBA (`width * height * 4` bytes).
    Rgba8,
}

impl CapturePixelFormat {
    /// Packed payload size in bytes for `width` x `height`.
    #[must_use]
    pub fn byte_len(self, width: u32, height: u32) -> usize {
        let (w, h) = (width as usize, height as usize);
        match self {
            Self::I420 => w * h + 2 * (w / 2) * (h / 2),
            Self::Rgba8 => w * h * 4,
        }
    }
}

/// Metadata attached to one frame as it enters [`AsyncReadbackRing`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadbackFrameMeta {
    /// Monotonic 0-based capture frame index.
    pub frame_index: u64,
    /// Presentation timestamp in nanoseconds on the capture timeline.
    pub pts_ns: i64,
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Delivered pixel format (may be `Rgba8` when width is not divisible by 8 and the caller
    /// converts on the encoder thread).
    pub pixel_format: CapturePixelFormat,
}

/// One completed frame drained from [`AsyncReadbackRing`].
#[derive(Debug)]
pub struct CapturedFrame {
    /// Frame metadata recorded when the copy was enqueued.
    pub meta: ReadbackFrameMeta,
    /// Tightly packed frame bytes in [`ReadbackFrameMeta::pixel_format`]. Return this buffer to
    /// [`FrameBufferPool::give`] once encoded to avoid per-frame allocations.
    pub pixels: Vec<u8>,
}

/// Outcome of [`AsyncReadbackRing::enqueue_texture`].
#[derive(Debug, Clone, PartialEq)]
pub enum EnqueueOutcome {
    /// The GPU copy and async map were queued without blocking.
    Queued {
        /// CPU time spent encoding and submitting the readback command buffer, in milliseconds.
        enqueue_ms: f64,
        /// Pixel layout written into the staging buffer.
        pixel_format: CapturePixelFormat,
    },
    /// Every staging slot is still in flight on the GPU; the frame was dropped rather than
    /// stalling the render thread.
    RingFull,
    /// The source texture did not match the ring's configured dimensions or lacked `COPY_SRC`.
    Error(String),
}

/// Why [`LiveCaptureBridge`] could not deliver a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadbackDropKind {
    /// All GPU readback ring slots were occupied; dropped without stalling.
    RingFull,
    /// `wgpu::Buffer::map_async` or `get_mapped_range` failed.
    MapError,
    /// Source texture mismatch or offscreen render error.
    RenderError,
}

/// Cumulative counters of an [`AsyncReadbackRing`].
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct RingStats {
    /// Configured staging slot count.
    pub ring_depth: usize,
    /// Slots currently in flight on the GPU.
    pub in_flight: usize,
    /// High-water mark of simultaneously in-flight slots.
    pub in_flight_peak: usize,
    /// Frames successfully queued for readback.
    pub enqueued: u64,
    /// Frames drained cleanly from mapped staging buffers.
    pub completed: u64,
    /// Frames dropped because every ring slot was occupied.
    pub dropped_ring_full: u64,
    /// Frames dropped because async buffer mapping failed.
    pub dropped_map_error: u64,
    /// True when the GPU BT.709 I420 compute pass is active.
    pub gpu_i420_active: bool,
    /// Cumulative CPU time spent draining mapped frames (ms).
    pub cpu_drain_ms_total: f64,
    /// Cumulative CPU time spent encoding/submitting readback copies (ms).
    pub cpu_enqueue_ms_total: f64,
    /// Worst single-frame CPU capture overhead (`drain + enqueue`, ms).
    pub cpu_overhead_ms_max: f64,
}

/// Bounded lock-protected pool of reusable CPU frame buffers shared between [`AsyncReadbackRing`]
/// and the downstream encoder thread so steady-state live capture performs zero heap allocations.
#[derive(Debug)]
pub struct FrameBufferPool {
    free: Mutex<Vec<Vec<u8>>>,
    max_buffers: usize,
}

impl FrameBufferPool {
    /// Creates an empty pool retaining at most `max_buffers` buffers.
    #[must_use]
    pub fn new(max_buffers: usize) -> Self {
        Self {
            free: Mutex::new(Vec::new()),
            max_buffers,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Vec<u8>>> {
        self.free.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes a buffer with at least `exact_len` capacity (cleared to length 0).
    #[must_use]
    pub fn take(&self, exact_len: usize) -> Vec<u8> {
        let kept = {
            let mut free = self.lock();
            free.iter()
                .position(|b| b.capacity() >= exact_len)
                .map(|i| free.swap_remove(i))
        };
        let mut buf = kept.unwrap_or_else(|| Vec::with_capacity(exact_len));
        buf.clear();
        if buf.capacity() < exact_len {
            buf.reserve_exact(exact_len - buf.capacity());
        }
        buf
    }

    /// Returns a buffer for reuse. Oversized or zero-capacity buffers are dropped outside the lock.
    pub fn give(&self, mut buf: Vec<u8>) {
        if buf.capacity() == 0 || buf.capacity() > MAX_POOLED_FRAME_BYTES || self.max_buffers == 0 {
            return;
        }
        buf.clear();
        let evicted = {
            let mut free = self.lock();
            if free.len() >= self.max_buffers {
                Some(buf)
            } else {
                free.push(buf);
                None
            }
        };
        drop(evicted);
    }

    /// Number of buffers currently parked in the pool.
    #[must_use]
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    /// True if no buffer is parked in the pool.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }
}

/// Uniform block uploaded to `shaders/live_capture_i420.wgsl`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
struct I420Params {
    width: u32,
    height: u32,
    padded_row_words: u32,
    bgra: u32,
}

/// The row of `live_capture_i420.wgsl` for the shader contract check.
pub(crate) fn contract_rows() -> Vec<crate::ContractRow> {
    vec![crate::contract_row!(
        "live_capture_i420.wgsl",
        "Params",
        I420Params {
            width,
            height,
            padded_row_words,
            bgra
        }
    )]
}

/// GPU compute pass that converts copied RGBA8/BGRA8 bytes into tightly packed BT.709 I420.
struct GpuI420Pass {
    pipeline: wgpu::ComputePipeline,
    bind_group: wgpu::BindGroup,
    params_buf: wgpu::Buffer,
    raw_buf: wgpu::Buffer,
    i420_buf: wgpu::Buffer,
    padded_row: u32,
    i420_bytes: u64,
    width: u32,
    height: u32,
    last_bgra: Option<u32>,
}

impl GpuI420Pass {
    fn new(device: &RenderDevice, width: u32, height: u32) -> Self {
        let padded_row =
            (width * 4).div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT) * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let raw_bytes = u64::from(padded_row) * u64::from(height);
        let i420_bytes = CapturePixelFormat::I420.byte_len(width, height) as u64;

        let shader = device.device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("live_capture_i420"),
            source: wgpu::ShaderSource::Wgsl(include_str!("../shaders/live_capture_i420.wgsl").into()),
        });
        let bgl = device
            .device
            .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("live_capture_i420_bgl"),
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::COMPUTE,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: None,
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
                ],
            });
        let layout = device
            .device
            .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("live_capture_i420_layout"),
                bind_group_layouts: &[Some(&bgl)],
                immediate_size: 0,
            });
        let pipeline = device
            .device
            .create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some("live_capture_i420_pipeline"),
                layout: Some(&layout),
                module: &shader,
                entry_point: Some("main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                cache: None,
            });
        let params_buf = device.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("live_capture_i420_params"),
            size: std::mem::size_of::<I420Params>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let raw_buf = device.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("live_capture_i420_raw"),
            size: raw_bytes,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::STORAGE,
            mapped_at_creation: false,
        });
        let i420_buf = device.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("live_capture_i420_out"),
            size: i420_bytes,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let bind_group = device.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("live_capture_i420_bg"),
            layout: &bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: params_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: raw_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: i420_buf.as_entire_binding(),
                },
            ],
        });
        Self {
            pipeline,
            bind_group,
            params_buf,
            raw_buf,
            i420_buf,
            padded_row,
            i420_bytes,
            width,
            height,
            last_bgra: None,
        }
    }

    fn record(
        &mut self,
        device: &RenderDevice,
        encoder: &mut wgpu::CommandEncoder,
        texture: &wgpu::Texture,
        bgra: bool,
        staging: &wgpu::Buffer,
    ) {
        let bgra_flag = u32::from(bgra);
        if self.last_bgra != Some(bgra_flag) {
            let params = I420Params {
                width: self.width,
                height: self.height,
                padded_row_words: self.padded_row / 4,
                bgra: bgra_flag,
            };
            device
                .queue
                .write_buffer(&self.params_buf, 0, bytemuck::bytes_of(&params));
            self.last_bgra = Some(bgra_flag);
        }
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &self.raw_buf,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(self.padded_row),
                    rows_per_image: Some(self.height),
                },
            },
            wgpu::Extent3d {
                width: self.width,
                height: self.height,
                depth_or_array_layers: 1,
            },
        );
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("live_capture_i420"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &self.bind_group, &[]);
            let tiles_x = self.width / 8;
            let tiles_y = self.height / 2;
            pass.dispatch_workgroups(tiles_x.div_ceil(8), tiles_y.div_ceil(8), 1);
        }
        encoder.copy_buffer_to_buffer(&self.i420_buf, 0, staging, 0, self.i420_bytes);
    }

    fn warmup(&mut self, device: &RenderDevice, staging: &wgpu::Buffer) {
        let params = I420Params {
            width: self.width,
            height: self.height,
            padded_row_words: self.padded_row / 4,
            bgra: 0,
        };
        device
            .queue
            .write_buffer(&self.params_buf, 0, bytemuck::bytes_of(&params));
        self.last_bgra = Some(0);
        let mut encoder = device
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("live_capture_i420_warmup"),
            });
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("live_capture_i420_warmup"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &self.bind_group, &[]);
            pass.dispatch_workgroups(1, 1, 1);
        }
        encoder.copy_buffer_to_buffer(&self.i420_buf, 0, staging, 0, self.i420_bytes.min(4096));
        device.queue.submit([encoder.finish()]);
        let _ = device.tracked().poll(wgpu::PollType::wait_indefinitely());
    }
}

struct InFlightSlot {
    slot_index: usize,
    meta: ReadbackFrameMeta,
    status: Arc<AtomicU8>,
    bgra: bool,
}

/// Fixed-capacity asynchronous GPU readback ring (ADR-15934).
pub struct AsyncReadbackRing {
    width: u32,
    height: u32,
    padded_row: u32,
    staging_bytes: u64,
    delivered_format: CapturePixelFormat,
    i420_pass: Option<GpuI420Pass>,
    slots: Vec<wgpu::Buffer>,
    free_slots: VecDeque<usize>,
    in_flight: VecDeque<InFlightSlot>,
    pool: Arc<FrameBufferPool>,
    stats: RingStats,
}

impl AsyncReadbackRing {
    /// Allocates a readback ring of `ring_depth` (`MIN_RING_DEPTH..=MAX_RING_DEPTH`) staging
    /// buffers for `width` x `height` frames in `pixel_format`.
    ///
    /// # Errors
    /// Returns an error if `width` or `height` is 0 or exceeds `device`'s 2D texture limit, or if
    /// `I420` is requested with odd dimensions.
    pub fn new(
        device: &RenderDevice,
        width: u32,
        height: u32,
        pixel_format: CapturePixelFormat,
        ring_depth: usize,
    ) -> Result<Self, String> {
        let limit = device.device.limits().max_texture_dimension_2d;
        if width == 0 || height == 0 || width > limit || height > limit {
            return Err(format!("capture size {width}x{height} is outside 1..={limit}"));
        }
        if pixel_format == CapturePixelFormat::I420 && (!width.is_multiple_of(2) || !height.is_multiple_of(2))
        {
            return Err(format!(
                "I420 capture requires even dimensions, got {width}x{height}"
            ));
        }
        let ring_depth = ring_depth.clamp(MIN_RING_DEPTH, MAX_RING_DEPTH);
        let padded_row =
            (width * 4).div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT) * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let use_gpu_i420 =
            pixel_format == CapturePixelFormat::I420 && width.is_multiple_of(8) && height.is_multiple_of(2);
        let (delivered_format, staging_bytes, mut i420_pass) = if use_gpu_i420 {
            let pass = GpuI420Pass::new(device, width, height);
            let bytes = pass.i420_bytes;
            (CapturePixelFormat::I420, bytes, Some(pass))
        } else {
            let bytes = u64::from(padded_row) * u64::from(height);
            (CapturePixelFormat::Rgba8, bytes, None)
        };

        let mut slots = Vec::with_capacity(ring_depth);
        let mut free_slots = VecDeque::with_capacity(ring_depth);
        for index in 0..ring_depth {
            let buffer = device.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("live_capture_staging"),
                size: staging_bytes,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            slots.push(buffer);
            free_slots.push_back(index);
        }
        if let (Some(pass), Some(first_slot)) = (i420_pass.as_mut(), slots.first()) {
            pass.warmup(device, first_slot);
        }
        let pool = Arc::new(FrameBufferPool::new(ring_depth + 96));
        // Pre-fault `ring_depth` CPU frame buffers up front so frame 0 does not pay OS mmap/page
        // fault latency on the render thread.
        let cpu_frame_bytes = delivered_format.byte_len(width, height);
        if cpu_frame_bytes <= MAX_POOLED_FRAME_BYTES {
            for _ in 0..ring_depth {
                pool.give(vec![0u8; cpu_frame_bytes]);
            }
        }
        Ok(Self {
            width,
            height,
            padded_row,
            staging_bytes,
            delivered_format,
            i420_pass,
            slots,
            free_slots,
            in_flight: VecDeque::with_capacity(ring_depth),
            pool,
            stats: RingStats {
                ring_depth,
                gpu_i420_active: use_gpu_i420,
                ..RingStats::default()
            },
        })
    }

    /// Width configured for this ring.
    #[must_use]
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Height configured for this ring.
    #[must_use]
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Actual pixel layout produced by this ring (`I420` when GPU packing is active, else `Rgba8`).
    #[must_use]
    pub fn delivered_format(&self) -> CapturePixelFormat {
        self.delivered_format
    }

    /// Shared CPU frame buffer pool so downstream encoder threads return consumed buffers.
    #[must_use]
    pub fn buffer_pool(&self) -> Arc<FrameBufferPool> {
        Arc::clone(&self.pool)
    }

    /// Current ring counters.
    #[must_use]
    pub fn stats(&self) -> RingStats {
        let mut stats = self.stats;
        stats.in_flight = self.in_flight.len();
        stats
    }

    /// Non-blocking poll and FIFO drain of all completed staging buffers.
    ///
    /// Calls `device.tracked().poll(wgpu::PollType::Poll)` once and never blocks waiting for the
    /// GPU. Returns `(drained_frames, map_errors, drain_ms)`.
    #[tracing::instrument(skip_all, target = "regia_render", name = "live_capture_poll")]
    pub fn poll_and_drain(
        &mut self,
        device: &RenderDevice,
        mut on_frame: impl FnMut(CapturedFrame),
    ) -> (usize, usize, f64) {
        let started = Instant::now();
        let _ = device.tracked().poll(wgpu::PollType::Poll);
        let (drained, map_errors) = self.drain_ready(&mut on_frame);
        let drain_ms = started.elapsed().as_secs_f64() * 1000.0;
        self.stats.cpu_drain_ms_total += drain_ms;
        (drained, map_errors, drain_ms)
    }

    /// Enqueues an asynchronous GPU readback of `texture` into the next free ring slot.
    ///
    /// Never blocks waiting for the GPU. If every staging slot is currently in flight, increments
    /// `dropped_ring_full` and returns [`EnqueueOutcome::RingFull`].
    #[tracing::instrument(skip_all, target = "regia_render", name = "live_capture_enqueue")]
    pub fn enqueue_texture(
        &mut self,
        device: &RenderDevice,
        texture: &wgpu::Texture,
        format: wgpu::TextureFormat,
        mut meta: ReadbackFrameMeta,
    ) -> EnqueueOutcome {
        if texture.width() != self.width || texture.height() != self.height {
            return EnqueueOutcome::Error(format!(
                "texture size {}x{} does not match capture ring {}x{}",
                texture.width(),
                texture.height(),
                self.width,
                self.height
            ));
        }
        if !texture.usage().contains(wgpu::TextureUsages::COPY_SRC) {
            return EnqueueOutcome::Error("capture source texture lacks COPY_SRC usage".into());
        }
        let Some(slot_index) = self.free_slots.pop_front() else {
            self.stats.dropped_ring_full += 1;
            return EnqueueOutcome::RingFull;
        };

        let started = Instant::now();
        let bgra = matches!(
            format,
            wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Bgra8UnormSrgb
        );
        let mut encoder = device
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("live_capture_readback"),
            });
        let staging = &self.slots[slot_index];
        if let Some(pass) = self.i420_pass.as_mut() {
            pass.record(device, &mut encoder, texture, bgra, staging);
        } else {
            encoder.copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo {
                    texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyBufferInfo {
                    buffer: staging,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(self.padded_row),
                        rows_per_image: Some(self.height),
                    },
                },
                wgpu::Extent3d {
                    width: self.width,
                    height: self.height,
                    depth_or_array_layers: 1,
                },
            );
        }
        device.queue.submit([encoder.finish()]);

        let status = Arc::new(AtomicU8::new(MAP_PENDING));
        let flag = Arc::clone(&status);
        staging.slice(..).map_async(wgpu::MapMode::Read, move |res| {
            flag.store(if res.is_ok() { MAP_OK } else { MAP_ERR }, Ordering::Release);
        });

        meta.width = self.width;
        meta.height = self.height;
        meta.pixel_format = self.delivered_format;
        self.in_flight.push_back(InFlightSlot {
            slot_index,
            meta,
            status,
            bgra,
        });
        self.stats.enqueued += 1;
        self.stats.in_flight = self.in_flight.len();
        if self.stats.in_flight > self.stats.in_flight_peak {
            self.stats.in_flight_peak = self.stats.in_flight;
        }
        let enqueue_ms = started.elapsed().as_secs_f64() * 1000.0;
        self.stats.cpu_enqueue_ms_total += enqueue_ms;
        EnqueueOutcome::Queued {
            enqueue_ms,
            pixel_format: self.delivered_format,
        }
    }

    /// Blocks until every in-flight staging buffer completes and drains them in strict FIFO order.
    /// Call only on capture stop.
    pub fn flush_all(
        &mut self,
        device: &RenderDevice,
        mut on_frame: impl FnMut(CapturedFrame),
    ) -> (usize, usize) {
        let mut total_drained = 0usize;
        let mut total_errors = 0usize;
        while !self.in_flight.is_empty() {
            let _ = device.tracked().poll(wgpu::PollType::wait_indefinitely());
            let (drained, errors) = self.drain_ready(&mut on_frame);
            total_drained += drained;
            total_errors += errors;
            if drained == 0 && errors == 0 {
                // Defensive exit if the device was lost and callbacks will not fire.
                while let Some(slot) = self.in_flight.pop_front() {
                    self.free_slots.push_back(slot.slot_index);
                    self.stats.dropped_map_error += 1;
                    total_errors += 1;
                }
                break;
            }
        }
        self.stats.in_flight = 0;
        (total_drained, total_errors)
    }

    fn drain_ready(&mut self, on_frame: &mut impl FnMut(CapturedFrame)) -> (usize, usize) {
        let mut drained = 0usize;
        let mut map_errors = 0usize;
        while let Some(front) = self.in_flight.front() {
            let state = front.status.load(Ordering::Acquire);
            if state == MAP_PENDING {
                break;
            }
            let Some(slot) = self.in_flight.pop_front() else {
                break;
            };
            if state == MAP_ERR {
                self.stats.dropped_map_error += 1;
                map_errors += 1;
                self.free_slots.push_back(slot.slot_index);
                continue;
            }
            let buffer = &self.slots[slot.slot_index];
            let mapped = match buffer.slice(..).get_mapped_range() {
                Ok(view) => view,
                Err(_) => {
                    self.stats.dropped_map_error += 1;
                    map_errors += 1;
                    self.free_slots.push_back(slot.slot_index);
                    continue;
                }
            };
            let pixels = if self.delivered_format == CapturePixelFormat::I420 {
                let len = self.staging_bytes as usize;
                let mut out = self.pool.take(len);
                out.extend_from_slice(&mapped[..len]);
                out
            } else {
                let row = (self.width * 4) as usize;
                let total = row * self.height as usize;
                let mut out = self.pool.take(total);
                if self.padded_row as usize == row {
                    out.extend_from_slice(&mapped[..total]);
                } else {
                    for y in 0..self.height as usize {
                        let start = y * self.padded_row as usize;
                        out.extend_from_slice(&mapped[start..start + row]);
                    }
                }
                if slot.bgra {
                    for px in out.as_chunks_mut::<4>().0 {
                        px.swap(0, 2);
                    }
                }
                out
            };
            drop(mapped);
            buffer.unmap();
            self.free_slots.push_back(slot.slot_index);
            self.stats.completed += 1;
            drained += 1;
            on_frame(CapturedFrame {
                meta: slot.meta,
                pixels,
            });
        }
        self.stats.in_flight = self.in_flight.len();
        (drained, map_errors)
    }

    fn note_frame_overhead(&mut self, frame_ms: f64) {
        if frame_ms > self.stats.cpu_overhead_ms_max {
            self.stats.cpu_overhead_ms_max = frame_ms;
        }
    }
}

/// Callback sink registered on [`LiveCaptureBridge`] by the active capture controller.
pub trait LiveFrameSink: Send + Sync {
    /// Returns metadata for the frame about to be enqueued, or `None` to skip this tick.
    fn next_frame_meta(&mut self) -> Option<ReadbackFrameMeta>;
    /// Called on the render thread once a prior frame has been copied into a pooled CPU buffer.
    fn on_frame(&mut self, frame: CapturedFrame, pool: &Arc<FrameBufferPool>);
    /// Called when a frame could not be enqueued or mapped.
    fn on_drop(&mut self, kind: ReadbackDropKind, frame_index: u64, pts_ns: i64, detail: String);
    /// Reports the render-thread CPU overhead (poll + drain + enqueue) of this tick, in ms.
    fn on_timing(&mut self, stats: RingStats, tick_overhead_ms: f64);
}

/// Configuration for attaching an active capture target to [`LiveCaptureBridge`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveCaptureTargetConfig {
    /// Capture width in pixels.
    pub width: u32,
    /// Capture height in pixels.
    pub height: u32,
    /// Include the window overlay / HUD.
    pub hud: bool,
    /// Requested pixel layout.
    pub pixel_format: CapturePixelFormat,
    /// Staging buffer ring depth (`MIN_RING_DEPTH..=MAX_RING_DEPTH`).
    pub ring_depth: usize,
}

struct ActiveBridge {
    config: LiveCaptureTargetConfig,
    ring: Option<AsyncReadbackRing>,
    sink: Box<dyn LiveFrameSink>,
    captured_this_tick: bool,
}

/// ECS resource connecting `regia_render`'s window and offscreen frame paths to an active live
/// capture session without coupling `regia_render` to `regia_media` or `regia_audio` (ADR-15934).
#[derive(Resource, Default)]
pub struct LiveCaptureBridge {
    active: Option<ActiveBridge>,
}

impl LiveCaptureBridge {
    /// True while a live capture session is attached.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.active.is_some()
    }

    /// Current capture target configuration, when active.
    #[must_use]
    pub fn config(&self) -> Option<LiveCaptureTargetConfig> {
        self.active.as_ref().map(|a| a.config)
    }

    /// Attaches a new live capture target and sink. Replaces any prior inactive state.
    pub fn start(&mut self, config: LiveCaptureTargetConfig, sink: Box<dyn LiveFrameSink>) {
        self.active = Some(ActiveBridge {
            config,
            ring: None,
            sink,
            captured_this_tick: false,
        });
    }

    /// Attaches a new live capture target and eagerly allocates and warms its [`AsyncReadbackRing`]
    /// (GPU compute pipeline, staging buffers, and CPU pool) so frame 0 incurs no cold-start stall.
    ///
    /// # Errors
    /// Returns an error if the target dimensions are invalid for `device`.
    pub fn start_prepared(
        &mut self,
        device: &RenderDevice,
        config: LiveCaptureTargetConfig,
        sink: Box<dyn LiveFrameSink>,
    ) -> Result<(), String> {
        let ring = AsyncReadbackRing::new(
            device,
            config.width,
            config.height,
            config.pixel_format,
            config.ring_depth,
        )?;
        self.active = Some(ActiveBridge {
            config,
            ring: Some(ring),
            sink,
            captured_this_tick: false,
        });
        Ok(())
    }

    /// Returns current ring counters if the ring has been initialized.
    #[must_use]
    pub fn ring_stats(&self) -> Option<RingStats> {
        self.active
            .as_ref()
            .and_then(|a| a.ring.as_ref().map(AsyncReadbackRing::stats))
    }

    /// Detaches the active capture, flushing any remaining in-flight GPU readbacks in FIFO order.
    pub fn stop_and_flush(&mut self, device: Option<&RenderDevice>) -> Option<RingStats> {
        let mut active = self.active.take()?;
        let mut ring = active.ring.take()?;
        if let Some(device) = device {
            let pool = ring.buffer_pool();
            let sink = &mut active.sink;
            let (_, errors) = ring.flush_all(device, |frame| sink.on_frame(frame, &pool));
            if errors > 0 {
                sink.on_drop(
                    ReadbackDropKind::MapError,
                    0,
                    0,
                    format!("{errors} in-flight readback slot(s) failed during stop flush"),
                );
            }
        }
        Some(ring.stats())
    }

    /// Called by `surface::render_windows` right before presenting the primary window surface.
    ///
    /// When the active capture matches the window's resolution, this taps the already-rendered
    /// surface directly with zero extra scene draw and zero GPU stall.
    pub(crate) fn try_capture_window_texture(
        &mut self,
        device: &RenderDevice,
        texture: &wgpu::Texture,
        format: wgpu::TextureFormat,
    ) -> bool {
        let Some(active) = self.active.as_mut() else {
            return false;
        };
        if active.captured_this_tick {
            return false;
        }
        if texture.width() != active.config.width || texture.height() != active.config.height {
            return false;
        }
        if !texture.usage().contains(wgpu::TextureUsages::COPY_SRC) {
            return false;
        }
        Self::capture_texture_inner(active, device, texture, format);
        active.captured_this_tick = true;
        true
    }

    fn capture_texture_inner(
        active: &mut ActiveBridge,
        device: &RenderDevice,
        texture: &wgpu::Texture,
        format: wgpu::TextureFormat,
    ) {
        if active.ring.is_none() {
            match AsyncReadbackRing::new(
                device,
                active.config.width,
                active.config.height,
                active.config.pixel_format,
                active.config.ring_depth,
            ) {
                Ok(ring) => active.ring = Some(ring),
                Err(err) => {
                    active.sink.on_drop(ReadbackDropKind::RenderError, 0, 0, err);
                    return;
                }
            }
        }
        let Some(ring) = active.ring.as_mut() else {
            return;
        };
        let pool = ring.buffer_pool();
        let (_, map_errors, drain_ms) = ring.poll_and_drain(device, |frame| {
            active.sink.on_frame(frame, &pool);
        });
        if map_errors > 0 {
            active.sink.on_drop(
                ReadbackDropKind::MapError,
                0,
                0,
                format!("{map_errors} readback map callback(s) failed"),
            );
        }
        let Some(meta) = active.sink.next_frame_meta() else {
            return;
        };
        let enqueue_ms = match ring.enqueue_texture(device, texture, format, meta) {
            EnqueueOutcome::Queued { enqueue_ms, .. } => enqueue_ms,
            EnqueueOutcome::RingFull => {
                active.sink.on_drop(
                    ReadbackDropKind::RingFull,
                    meta.frame_index,
                    meta.pts_ns,
                    format!(
                        "GPU readback ring full ({} slots in flight)",
                        ring.stats().ring_depth
                    ),
                );
                0.0
            }
            EnqueueOutcome::Error(err) => {
                active
                    .sink
                    .on_drop(ReadbackDropKind::RenderError, meta.frame_index, meta.pts_ns, err);
                0.0
            }
        };
        let overhead_ms = drain_ms + enqueue_ms;
        ring.note_frame_overhead(overhead_ms);
        active.sink.on_timing(ring.stats(), overhead_ms);
    }
}

/// `Render` system that captures an offscreen frame at the configured live-capture resolution when
/// the app is headless or when the capture resolution differs from the primary window surface.
#[tracing::instrument(skip_all, target = "regia_render", name = "live_capture_offscreen")]
pub(crate) fn capture_offscreen_if_needed(world: &mut World) {
    let config = match world.get_resource_mut::<LiveCaptureBridge>() {
        Some(mut bridge) => match bridge.active.as_mut() {
            Some(active) if active.captured_this_tick => {
                active.captured_this_tick = false;
                return;
            }
            Some(active) => active.config,
            None => return,
        },
        None => return,
    };
    let Some(device) = world.get_resource::<RenderDevice>().cloned() else {
        return;
    };
    if !world.contains_resource::<RuntimeRenderer>() || !world.contains_resource::<ExtractedFrame>() {
        return;
    }
    let drawn = world.resource_scope(|world, mut runtime: Mut<RuntimeRenderer>| {
        let extracted = world.resource::<ExtractedFrame>();
        sync_view_tables(
            &mut runtime.0,
            extracted,
            ViewTables {
                overrides: world.get_resource::<crate::ExtractedRenderOverrides>(),
                scalar_overlays: world.get_resource::<crate::ExtractedScalarOverlays>(),
                shading: world.get_resource::<crate::ExtractedMaterialShading>(),
                skinning: world.get_resource::<crate::ExtractedSkinning>(),
            },
        );
        let overlay = if config.hud {
            world.get_resource::<WindowOverlay>()
        } else {
            None
        };
        runtime.render_window_views_offscreen(&device, extracted, (config.width, config.height), overlay)
    });
    let Some(mut bridge) = world.get_resource_mut::<LiveCaptureBridge>() else {
        return;
    };
    let Some(active) = bridge.active.as_mut() else {
        return;
    };
    active.captured_this_tick = false;
    match drawn {
        Ok(target) => {
            LiveCaptureBridge::capture_texture_inner(
                active,
                &device,
                &target.texture,
                wgpu::TextureFormat::Rgba8UnormSrgb,
            );
        }
        Err(err) => {
            if let Some(meta) = active.sink.next_frame_meta() {
                active
                    .sink
                    .on_drop(ReadbackDropKind::RenderError, meta.frame_index, meta.pts_ns, err);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// CPU reference BT.709 limited-range RGBA -> I420 (exact formula of ITU-R BT.709-6 § 3).
    fn cpu_rgba_to_i420(rgba: &[u8], width: u32, height: u32) -> Vec<u8> {
        const YR: i64 = 11_966;
        const YG: i64 = 40_254;
        const YB: i64 = 4_064;
        const UR: i64 = -6_596;
        const UG: i64 = -22_189;
        const UB: i64 = 28_784;
        const VR: i64 = 28_784;
        const VG: i64 = -26_145;
        const VB: i64 = -2_639;
        const HALF: i64 = 1 << 15;
        let (w, h) = (width as usize, height as usize);
        let mut out = vec![0u8; CapturePixelFormat::I420.byte_len(width, height)];
        let (luma, chroma) = out.split_at_mut(w * h);
        let (cb, cr) = chroma.split_at_mut((w / 2) * (h / 2));
        let px = |x: usize, y: usize| {
            let i = (y * w + x) * 4;
            (i64::from(rgba[i]), i64::from(rgba[i + 1]), i64::from(rgba[i + 2]))
        };
        for y in 0..h {
            for x in 0..w {
                let (r, g, b) = px(x, y);
                luma[y * w + x] = (16 + ((YR * r + YG * g + YB * b + HALF) >> 16)).clamp(16, 235) as u8;
            }
        }
        for cy in 0..h / 2 {
            for cx in 0..w / 2 {
                let (mut r, mut g, mut b) = (0, 0, 0);
                for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                    let (pr, pg, pb) = px(cx * 2 + dx, cy * 2 + dy);
                    r += pr;
                    g += pg;
                    b += pb;
                }
                cb[cy * (w / 2) + cx] =
                    (128 + ((UR * r + UG * g + UB * b + (HALF << 2)) >> 18)).clamp(16, 240) as u8;
                cr[cy * (w / 2) + cx] =
                    (128 + ((VR * r + VG * g + VB * b + (HALF << 2)) >> 18)).clamp(16, 240) as u8;
            }
        }
        out
    }

    fn upload_test_texture(
        device: &RenderDevice,
        width: u32,
        height: u32,
        format: wgpu::TextureFormat,
        bytes: &[u8],
    ) -> wgpu::Texture {
        let texture = device.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("live_capture_test_tex"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        device.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            bytes,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(width * 4),
                rows_per_image: Some(height),
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        texture
    }

    #[test]
    fn frame_buffer_pool_reuses_buffers_and_respects_cap() {
        let pool = FrameBufferPool::new(2);
        let mut a = pool.take(1024);
        a.resize(1024, 9);
        let ptr = a.as_ptr();
        pool.give(a);
        assert_eq!(pool.len(), 1);
        let b = pool.take(1024);
        assert_eq!(b.as_ptr(), ptr, "buffer allocation is reused");
        assert!(b.is_empty());
        pool.give(b);
        pool.give(Vec::with_capacity(1024));
        pool.give(Vec::with_capacity(1024));
        assert_eq!(pool.len(), 2, "pool never grows beyond its bound");
    }

    #[test]
    fn gpu_i420_compute_matches_cpu_reference_bit_for_bit_for_rgba_and_bgra() {
        let (_turn, device) = crate::device::isolated_test_device();
        let (w, h) = (32, 16);
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        let mut bgra = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                let r = ((x * 7 + y * 13) & 0xff) as u8;
                let g = ((x * 19 + y * 3 + 41) & 0xff) as u8;
                let b = ((x * 5 + y * 29 + 97) & 0xff) as u8;
                rgba.extend_from_slice(&[r, g, b, 255]);
                bgra.extend_from_slice(&[b, g, r, 255]);
            }
        }
        let expected = cpu_rgba_to_i420(&rgba, w, h);

        let tex_rgba = upload_test_texture(&device, w, h, wgpu::TextureFormat::Rgba8UnormSrgb, &rgba);
        let tex_bgra = upload_test_texture(&device, w, h, wgpu::TextureFormat::Bgra8UnormSrgb, &bgra);

        let mut ring = AsyncReadbackRing::new(&device, w, h, CapturePixelFormat::I420, 3).expect("ring");
        assert!(ring.stats().gpu_i420_active);
        let meta0 = ReadbackFrameMeta {
            frame_index: 0,
            pts_ns: 0,
            width: w,
            height: h,
            pixel_format: CapturePixelFormat::I420,
        };
        let meta1 = ReadbackFrameMeta {
            frame_index: 1,
            pts_ns: 16_666_666,
            width: w,
            height: h,
            pixel_format: CapturePixelFormat::I420,
        };
        assert!(matches!(
            ring.enqueue_texture(&device, &tex_rgba, wgpu::TextureFormat::Rgba8UnormSrgb, meta0),
            EnqueueOutcome::Queued {
                pixel_format: CapturePixelFormat::I420,
                ..
            }
        ));
        assert!(matches!(
            ring.enqueue_texture(&device, &tex_bgra, wgpu::TextureFormat::Bgra8UnormSrgb, meta1),
            EnqueueOutcome::Queued {
                pixel_format: CapturePixelFormat::I420,
                ..
            }
        ));

        let mut frames = Vec::new();
        let (drained, errors) = ring.flush_all(&device, |f| frames.push(f));
        assert_eq!((drained, errors), (2, 0));
        assert_eq!(frames[0].meta.frame_index, 0);
        assert_eq!(frames[1].meta.frame_index, 1);
        assert_eq!(frames[0].pixels, expected, "RGBA8 sRGB GPU I420 bit-exact");
        assert_eq!(frames[1].pixels, expected, "BGRA8 sRGB GPU I420 bit-exact");
    }

    #[test]
    fn ring_reports_ring_full_without_stalling_and_drains_in_fifo_order() {
        let (_turn, device) = crate::device::isolated_test_device();
        let (w, h) = (16, 16);
        let rgba = vec![128u8; (w * h * 4) as usize];
        let tex = upload_test_texture(&device, w, h, wgpu::TextureFormat::Rgba8Unorm, &rgba);
        let mut ring = AsyncReadbackRing::new(&device, w, h, CapturePixelFormat::Rgba8, 2).expect("ring");

        // Fill all 2 slots without polling so the 3rd enqueue must report RingFull without stalling.
        for idx in 0..2u64 {
            let meta = ReadbackFrameMeta {
                frame_index: idx,
                pts_ns: (idx as i64) * 16_666_666,
                width: w,
                height: h,
                pixel_format: CapturePixelFormat::Rgba8,
            };
            assert!(matches!(
                ring.enqueue_texture(&device, &tex, wgpu::TextureFormat::Rgba8Unorm, meta),
                EnqueueOutcome::Queued { .. }
            ));
        }
        let overflow_meta = ReadbackFrameMeta {
            frame_index: 2,
            pts_ns: 33_333_333,
            width: w,
            height: h,
            pixel_format: CapturePixelFormat::Rgba8,
        };
        assert_eq!(
            ring.enqueue_texture(&device, &tex, wgpu::TextureFormat::Rgba8Unorm, overflow_meta),
            EnqueueOutcome::RingFull
        );
        assert_eq!(ring.stats().dropped_ring_full, 1);
        assert_eq!(ring.stats().in_flight_peak, 2);

        let mut drained_ids = Vec::new();
        let (drained, errors) = ring.flush_all(&device, |frame| {
            drained_ids.push(frame.meta.frame_index);
        });
        assert_eq!((drained, errors), (2, 0));
        assert_eq!(drained_ids, vec![0, 1]);
        assert_eq!(ring.stats().completed, 2);
    }
}
