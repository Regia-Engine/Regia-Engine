// SPDX-License-Identifier: MPL-2.0
//! The GPU twin of [`super::GiDenoiser`]: the same passes in compute
//! (`shaders/gi_denoise.wgsl`: reproject, anti-lag, temporal, variance, à-trous, store), on
//! storage buffers.
//!
//! [`GiDenoiseGpu::denoise`] uploads one frame, runs the passes in one compute pass and reads
//! the result back (it blocks on the readback: an offline, tool and test entry point, not a
//! frame-path one). The history stays on the GPU between calls. The CPU reference is the
//! specification: `tests/gi_denoise_gpu.rs` holds the two within a small tolerance on every
//! regression scenario.
//!
//! [`GiDenoiseGpu::denoise_demodulated`] is the mode for a signal that holds the surface color: the
//! shader divides by the reflectance packed beside the input, and one more pass multiplies it back.
//!
//! [`GiDenoiseGpu::denoise_retraced`] takes the previous frame's retraced samples: the passes of
//! `shaders/gi_confidence.wgsl` turn them into the history confidence before the temporal pass
//! reads it ([`super::confidence`], ADR-16976).

use super::confidence::{MAX_CONFIDENCE_PASSES, confidence_cells};
use super::demodulate::{Reflectance, floored};
use super::grid_gpu::{GridCells, GridSources, GridStage, GridTiles};
use super::{
    GiConfidence, GiDenoiseError, GiDenoiseGrid, GiDenoiseInput, GiDenoiseOutput, GiDenoiseSettings,
    GiRetraceSample,
};
use crate::RenderDevice;
use crate::frame_work::counted::*;

/// The module the pipelines compile: the denoiser's passes with the history confidence passes
/// behind them (`gi_confidence.wgsl` uses the denoiser's declarations).
pub(crate) const MODULE_SOURCE: &str = concat!(
    include_str!("../../shaders/gi_denoise.wgsl"),
    "\n",
    include_str!("../../shaders/gi_confidence.wgsl"),
);
const WORKGROUP: u32 = 8;
/// `vec4<f32>` slots per pixel in the frame input, history and temporal buffers.
pub(crate) const INPUT_SLOTS: u64 = 3;
const HISTORY_SLOTS: u64 = 3;
pub(crate) const ACC_SLOTS: u64 = 3;
const VEC4: u64 = 16;
/// Parameter slots: one for the reproject, anti-lag, temporal, variance and store passes, one
/// per à-trous pass, one per confidence filter pass.
const PARAM_SLOTS: u64 = CONFIDENCE_PARAM_SLOT as u64 + MAX_CONFIDENCE_PASSES as u64;
/// The parameter slot of the first confidence filter pass; pass `k` uses slot
/// `CONFIDENCE_PARAM_SLOT + k`.
const CONFIDENCE_PARAM_SLOT: u32 = 1 + super::MAX_ATROUS_ITERATIONS;
/// Sections of the confidence cell buffer: the samples and the filter's two buffers.
pub(crate) const CELL_SECTIONS: u64 = 3;
/// `Params::size.w` bits: the history is valid.
const FLAG_HISTORY: u32 = 1;
/// The stored history takes the color of the first à-trous pass.
const FLAG_STORE_FIRST_PASS: u32 = 2;
/// The input holds the surface color.
const FLAG_DEMODULATE: u32 = 4;
/// The cell buffer holds this frame's history confidence.
const FLAG_CONFIDENCE: u32 = 8;

/// `Params` in the shader. Every user of the shader fills it with [`ParamsGpu::new`], so a field
/// added to one side cannot be missing from another copy.
#[repr(C)]
#[derive(Clone, Copy, Debug, bytemuck::Pod, bytemuck::Zeroable)]
pub(crate) struct ParamsGpu {
    size: [u32; 4],
    temporal: [f32; 4],
    edge: [f32; 4],
    extra: [f32; 4],
    antilag: [f32; 4],
    fast: [f32; 4],
    confidence: [f32; 4],
}

impl ParamsGpu {
    /// The parameters of a `width × height` frame whose à-trous taps are `spacing` pixels apart.
    pub(crate) fn new(s: &GiDenoiseSettings, width: u32, height: u32, spacing: u32, flags: u32) -> Self {
        let side = s.antilag_block;
        Self {
            size: [width, height, spacing, flags],
            temporal: [s.alpha_color, s.alpha_moments, s.max_history, s.depth_tolerance],
            edge: [s.normal_tolerance, s.sigma_depth, s.depth_epsilon, s.sigma_normal],
            extra: [
                s.sigma_luminance,
                s.spatial_variance_frames,
                s.variance_radius as f32,
                s.confidence_sensitivity,
            ],
            antilag: [
                s.antilag_sigma,
                side as f32,
                width.div_ceil(side) as f32,
                height.div_ceil(side) as f32,
            ],
            fast: [s.fast_frames, s.fast_band, s.fast_floor, s.fast_restart],
            confidence: {
                let (cols, rows) = confidence_cells(width, height, s.confidence_divisor);
                [
                    s.confidence_divisor as f32,
                    cols as f32,
                    rows as f32,
                    s.confidence_passes as f32,
                ]
            },
        }
    }

    /// The parameters of the confidence filter pass that runs after `done` others.
    pub(crate) fn confidence_pass(mut self, done: u32) -> Self {
        self.confidence[3] = done as f32;
        self
    }
}

/// Bytes of the confidence cell buffer at a `width × height` frame and `divisor`-pixel cells:
/// three `vec4<f32>` per cell.
#[must_use]
pub fn confidence_bytes(width: u32, height: u32, divisor: u32) -> u64 {
    let (cols, rows) = confidence_cells(width, height, divisor);
    u64::from(cols) * u64::from(rows) * CELL_SECTIONS * VEC4
}

/// GPU time of one [`GiDenoiseGpu`] frame, from timestamp queries around its compute passes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GiDenoiseGpuTime {
    /// The history-confidence passes (cell init and the 5×5 passes), ms. `None` on a frame that
    /// ran without them.
    pub confidence_ms: Option<f32>,
    /// Every other pass of the frame, ms.
    pub denoise_ms: f32,
}

/// Timestamp queries of one frame: 0 and 1 around the confidence passes, 2 and 3 around the rest.
struct Stamps {
    set: wgpu::QuerySet,
    /// Queries 0 and 1 at byte 0, 2 and 3 at [`wgpu::QUERY_RESOLVE_BUFFER_ALIGNMENT`].
    resolve: wgpu::Buffer,
}

/// Bytes of one resolved pair of timestamps.
const STAMP_PAIR_BYTES: u64 = 16;

impl Stamps {
    fn new(device: &RenderDevice) -> Option<Self> {
        if !device.device.features().contains(wgpu::Features::TIMESTAMP_QUERY) {
            return None;
        }
        let set = device.device.create_query_set(&wgpu::QuerySetDescriptor {
            label: Some("gi denoise stamps"),
            ty: wgpu::QueryType::Timestamp,
            count: 4,
        });
        let resolve = device.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("gi denoise stamps resolve"),
            size: wgpu::QUERY_RESOLVE_BUFFER_ALIGNMENT + STAMP_PAIR_BYTES,
            usage: wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        Some(Self { set, resolve })
    }

    /// Stamps `first` at the start of a compute pass and `first + 1` at its end.
    fn around(&self, first: u32) -> wgpu::ComputePassTimestampWrites<'_> {
        wgpu::ComputePassTimestampWrites {
            query_set: &self.set,
            beginning_of_pass_write_index: Some(first),
            end_of_pass_write_index: Some(first + 1),
        }
    }
}

/// Milliseconds between the two timestamps in `words` (low word first), `period_ns` per tick.
/// `None` when the pair is unwritten, equal or reversed, or the period is not positive.
fn stamp_ms(words: &[f32], period_ns: f32) -> Option<f32> {
    let [b0, b1, e0, e1] = *words else {
        return None;
    };
    let begin = u64::from(b0.to_bits()) | (u64::from(b1.to_bits()) << 32);
    let end = u64::from(e0.to_bits()) | (u64::from(e1.to_bits()) << 32);
    (end > begin && period_ns > 0.0).then(|| ((end - begin) as f64 * f64::from(period_ns) / 1.0e6) as f32)
}

/// What the last frame's confidence passes ran with, for [`GiDenoiseGpu::read_confidence`].
#[derive(Clone, Copy, Debug)]
struct ConfidenceRun {
    width: u32,
    height: u32,
    divisor: u32,
    passes: u32,
    sensitivity: f32,
}

struct Buffers {
    size: (u32, u32),
    /// The cell side `cells` and the bind groups were built for; 0 while history confidence is off.
    divisor: u32,
    input: wgpu::Buffer,
    /// Bound only (the bind groups read and write it).
    history: wgpu::Buffer,
    /// Anti-lag squares, sized for the smallest square (2 px); bound only.
    blocks: wgpu::Buffer,
    /// Confidence cells: the retraced samples and the filter's two buffers. `None` while history
    /// confidence is off; the bind groups then hold `blocks` in their place, which no pass reads.
    cells: Option<wgpu::Buffer>,
    acc: wgpu::Buffer,
    ping: wgpu::Buffer,
    pong: wgpu::Buffer,
    /// `src` = pong, `dst` = ping.
    to_ping: wgpu::BindGroup,
    /// `src` = ping, `dst` = pong.
    to_pong: wgpu::BindGroup,
}

/// The GPU denoiser: pipelines, buffers sized to the last frame, and the history.
pub struct GiDenoiseGpu {
    device: RenderDevice,
    settings: GiDenoiseSettings,
    layout: wgpu::BindGroupLayout,
    reproject: wgpu::ComputePipeline,
    antilag: wgpu::ComputePipeline,
    temporal: wgpu::ComputePipeline,
    variance: wgpu::ComputePipeline,
    atrous: wgpu::ComputePipeline,
    store: wgpu::ComputePipeline,
    remodulate: wgpu::ComputePipeline,
    confidence_init: wgpu::ComputePipeline,
    confidence_filter: wgpu::ComputePipeline,
    params: wgpu::Buffer,
    param_stride: u64,
    buffers: Option<Buffers>,
    /// Times the buffers were built.
    builds: u64,
    /// The debug grid, from the first [`Self::denoise_with_grid`] on.
    grid: Option<GridTiles>,
    has_history: bool,
    /// Whether the history holds light divided by the reflectance.
    demodulated: bool,
    /// The confidence passes of the last frame, when they ran.
    confidence: Option<ConfidenceRun>,
    /// Timestamp queries, on a device that has them.
    stamps: Option<Stamps>,
    /// The last frame's GPU time, when it was measured.
    gpu_time: Option<GiDenoiseGpuTime>,
    frames: u64,
}

impl std::fmt::Debug for GiDenoiseGpu {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GiDenoiseGpu")
            .field("settings", &self.settings)
            .field("size", &self.buffers.as_ref().map(|b| b.size))
            .field("has_history", &self.has_history)
            .field("frames", &self.frames)
            .finish_non_exhaustive()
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

/// Waits for `staging` to map and returns its bytes as little-endian floats.
fn read_floats(device: &RenderDevice, staging: &wgpu::Buffer) -> Result<Vec<f32>, GiDenoiseError> {
    let (tx, rx) = std::sync::mpsc::channel();
    staging.slice(..).map_async(wgpu::MapMode::Read, move |r| {
        let _ = tx.send(r);
    });
    device
        .tracked()
        .poll(wgpu::PollType::wait_indefinitely())
        .map_err(|e| GiDenoiseError::Gpu(format!("poll: {e}")))?;
    rx.recv()
        .map_err(|_| GiDenoiseError::Gpu("map callback dropped".into()))?
        .map_err(|e| GiDenoiseError::Gpu(format!("map: {e}")))?;
    let mapped = staging
        .slice(..)
        .get_mapped_range()
        .map_err(|e| GiDenoiseError::Gpu(format!("mapped range: {e}")))?;
    let floats: Vec<f32> = mapped
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| f32::from_le_bytes(*b))
        .collect();
    drop(mapped);
    staging.unmap();
    Ok(floats)
}

impl GiDenoiseGpu {
    /// Compiles the passes on `device`.
    ///
    /// # Errors
    ///
    /// [`GiDenoiseError::InvalidSetting`] when `settings` fails validation.
    pub fn new(device: &RenderDevice, settings: GiDenoiseSettings) -> Result<Self, GiDenoiseError> {
        settings.validate()?;
        let d = device.tracked();
        let module = device.device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("gi denoise"),
            source: crate::wgsl_source(MODULE_SOURCE),
        });
        let layout = device
            .device
            .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("gi denoise bgl"),
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::COMPUTE,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: true,
                            min_binding_size: wgpu::BufferSize::new(size_of::<ParamsGpu>() as u64),
                        },
                        count: None,
                    },
                    storage_entry(1, true),
                    storage_entry(2, false),
                    storage_entry(3, false),
                    storage_entry(4, true),
                    storage_entry(5, false),
                    storage_entry(6, false),
                    storage_entry(7, false),
                ],
            });
        let pipeline_layout = device
            .device
            .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("gi denoise"),
                bind_group_layouts: &[Some(&layout)],
                immediate_size: 0,
            });
        let pipe = |entry: &str| {
            d.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(entry),
                layout: Some(&pipeline_layout),
                module: &module,
                entry_point: Some(entry),
                compilation_options: Default::default(),
                cache: crate::pipeline_cache::cache_for(&device.device).as_deref(),
            })
        };
        let reproject = pipe("reproject");
        let antilag = pipe("antilag");
        let temporal = pipe("temporal");
        let variance = pipe("variance");
        let atrous = pipe("atrous");
        let store = pipe("store_history");
        let remodulate = pipe("remodulate");
        let confidence_init = pipe("confidence_init");
        let confidence_filter = pipe("confidence_filter");
        let align = u64::from(device.device.limits().min_uniform_buffer_offset_alignment).max(1);
        let param_stride = (size_of::<ParamsGpu>() as u64).div_ceil(align) * align;
        let params = device.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("gi denoise params"),
            size: param_stride * PARAM_SLOTS,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Ok(Self {
            device: device.clone(),
            settings,
            layout,
            reproject,
            antilag,
            temporal,
            variance,
            atrous,
            store,
            remodulate,
            confidence_init,
            confidence_filter,
            params,
            param_stride,
            buffers: None,
            builds: 0,
            grid: None,
            has_history: false,
            demodulated: false,
            confidence: None,
            stamps: Stamps::new(device),
            gpu_time: None,
            frames: 0,
        })
    }

    /// The settings in use.
    #[must_use]
    pub fn settings(&self) -> &GiDenoiseSettings {
        &self.settings
    }

    /// Replaces the settings; the history is kept (as [`super::GiDenoiser::set_settings`]).
    ///
    /// # Errors
    ///
    /// [`GiDenoiseError::InvalidSetting`]; the old settings stay.
    pub fn set_settings(&mut self, settings: GiDenoiseSettings) -> Result<(), GiDenoiseError> {
        settings.validate()?;
        self.settings = settings;
        Ok(())
    }

    /// Drops the history (a camera cut).
    pub fn reset(&mut self) {
        self.has_history = false;
    }

    /// Frames denoised since construction.
    #[must_use]
    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// GPU time of the last frame's passes; `None` before the first frame, on a device without
    /// timestamp queries, or when the device returned no usable pair of timestamps.
    #[must_use]
    pub fn last_gpu_time(&self) -> Option<GiDenoiseGpuTime> {
        self.gpu_time
    }

    /// Builds the buffers for a `width × height` frame (dropping the history) when the size
    /// changed, and the confidence cells and bind groups when the size or the cell side did (the
    /// history stays).
    fn ensure_buffers(&mut self, width: u32, height: u32) -> Result<(), GiDenoiseError> {
        let divisor = if self.settings.confidence {
            self.settings.confidence_divisor
        } else {
            0
        };
        let same_size = self.buffers.as_ref().is_some_and(|b| b.size == (width, height));
        if same_size && self.buffers.as_ref().is_some_and(|b| b.divisor == divisor) {
            return Ok(());
        }
        let pixels = u64::from(width) * u64::from(height);
        let largest = pixels * INPUT_SLOTS.max(HISTORY_SLOTS) * VEC4;
        let limit = self.device.device.limits().max_storage_buffer_binding_size;
        if largest > limit {
            return Err(GiDenoiseError::Gpu(format!(
                "{width}×{height} needs a {largest}-byte storage buffer; the device allows {limit}"
            )));
        }
        let buffer = |label: &str, slots: u64, extra: wgpu::BufferUsages| {
            self.device.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: pixels * slots * VEC4,
                usage: wgpu::BufferUsages::STORAGE | extra,
                mapped_at_creation: false,
            })
        };
        let (input, history, blocks, acc, ping, pong) = match self.buffers.take() {
            Some(b) if same_size => (b.input, b.history, b.blocks, b.acc, b.ping, b.pong),
            _ => {
                self.has_history = false;
                let squares = u64::from(width.div_ceil(2)) * u64::from(height.div_ceil(2));
                let blocks = self.device.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("gi denoise anti-lag squares"),
                    size: squares * VEC4,
                    usage: wgpu::BufferUsages::STORAGE,
                    mapped_at_creation: false,
                });
                (
                    buffer("gi denoise input", INPUT_SLOTS, wgpu::BufferUsages::COPY_DST),
                    buffer("gi denoise history", HISTORY_SLOTS, wgpu::BufferUsages::empty()),
                    blocks,
                    buffer("gi denoise temporal", ACC_SLOTS, wgpu::BufferUsages::COPY_SRC),
                    buffer("gi denoise ping", 1, wgpu::BufferUsages::COPY_SRC),
                    buffer("gi denoise pong", 1, wgpu::BufferUsages::COPY_SRC),
                )
            }
        };
        let cells = (divisor > 0).then(|| {
            self.device.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("gi denoise confidence cells"),
                size: confidence_bytes(width, height, divisor),
                usage: wgpu::BufferUsages::STORAGE
                    | wgpu::BufferUsages::COPY_DST
                    | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: false,
            })
        });
        let d = self.device.tracked();
        let bind = |src: &wgpu::Buffer, dst: &wgpu::Buffer, label: &str| {
            d.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some(label),
                layout: &self.layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                            buffer: &self.params,
                            offset: 0,
                            size: wgpu::BufferSize::new(size_of::<ParamsGpu>() as u64),
                        }),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: input.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: history.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: acc.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 4,
                        resource: src.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 5,
                        resource: dst.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 6,
                        resource: blocks.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 7,
                        resource: cells.as_ref().unwrap_or(&blocks).as_entire_binding(),
                    },
                ],
            })
        };
        let to_ping = bind(&pong, &ping, "gi denoise to ping");
        let to_pong = bind(&ping, &pong, "gi denoise to pong");
        self.buffers = Some(Buffers {
            size: (width, height),
            divisor,
            input,
            history,
            blocks,
            cells,
            acc,
            ping,
            pong,
            to_ping,
            to_pong,
        });
        self.builds += 1;
        self.confidence = None;
        Ok(())
    }

    /// Filters one frame on the GPU and reads it back (blocking). Same contract as
    /// [`super::GiDenoiser::denoise`].
    ///
    /// # Errors
    ///
    /// [`GiDenoiseError::EmptyFrame`], [`GiDenoiseError::SizeMismatch`], or
    /// [`GiDenoiseError::Gpu`] when the frame does not fit the device's storage buffers or the
    /// readback fails.
    pub fn denoise(&mut self, input: &GiDenoiseInput<'_>) -> Result<GiDenoiseOutput, GiDenoiseError> {
        self.run(input, None, None, false).map(|(out, _)| out)
    }

    /// Filters a signal that holds the surface color, on the GPU. Same contract as
    /// [`super::GiDenoiser::denoise_demodulated`].
    ///
    /// # Errors
    ///
    /// As [`Self::denoise`]; [`GiDenoiseError::SizeMismatch`] also when `reflectance` does not hold
    /// one value per pixel.
    pub fn denoise_demodulated(
        &mut self,
        input: &GiDenoiseInput<'_>,
        reflectance: &[[f32; 3]],
    ) -> Result<GiDenoiseOutput, GiDenoiseError> {
        self.run(input, Some(reflectance), None, false)
            .map(|(out, _)| out)
    }

    /// Filters one frame with the previous frame's retraced samples, on the GPU. Same contract as
    /// [`super::GiDenoiser::denoise_retraced`].
    ///
    /// # Errors
    ///
    /// As [`Self::denoise_demodulated`]; [`GiDenoiseError::SizeMismatch`] also when `retrace` does
    /// not hold one sample per confidence cell.
    pub fn denoise_retraced(
        &mut self,
        input: &GiDenoiseInput<'_>,
        reflectance: Option<&[[f32; 3]]>,
        retrace: &[GiRetraceSample],
    ) -> Result<GiDenoiseOutput, GiDenoiseError> {
        self.run(input, reflectance, Some(retrace), false)
            .map(|(out, _)| out)
    }

    /// The confidence the last frame used, read back from the GPU: `None` when it ran without
    /// retraced samples, without history or with [`GiDenoiseSettings::confidence`] off.
    ///
    /// # Errors
    ///
    /// [`GiDenoiseError::Gpu`] when the readback fails.
    pub fn read_confidence(&mut self) -> Result<Option<GiConfidence>, GiDenoiseError> {
        let cells = self.buffers.as_ref().and_then(|b| b.cells.as_ref());
        let (Some(run), Some(cells)) = (self.confidence, cells) else {
            return Ok(None);
        };
        let (cols, rows) = confidence_cells(run.width, run.height, run.divisor);
        let section = u64::from(cols) * u64::from(rows) * VEC4;
        // The section the last filter pass wrote.
        let offset = u64::from(1 + run.passes % 2) * section;
        let staging = self.device.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("gi denoise confidence readback"),
            size: section,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = self
            .device
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("gi denoise confidence readback"),
            });
        encoder.copy_buffer_to_buffer(cells, offset, &staging, 0, section);
        self.device.queue.submit([encoder.finish()]);
        let floats = read_floats(&self.device, &staging)?;
        let (slots, _) = floats.as_chunks::<4>();
        Ok(Some(GiConfidence {
            cols,
            rows,
            divisor: run.divisor,
            width: run.width,
            height: run.height,
            cells: slots
                .iter()
                .map(|v| 1.0 - (run.sensitivity * v[0]).clamp(0.0, 1.0))
                .collect(),
            retraces: slots.iter().filter(|v| v[2] > 0.0).count() as u32,
        }))
    }

    /// Filters one frame, with the reflectance of a signal that holds the surface color, and reads
    /// back the debug grid beside the output: the image of [`super::GiDenoiseStages::grid`], built on
    /// the GPU while the passes run.
    ///
    /// # Errors
    ///
    /// As [`Self::denoise_demodulated`].
    pub fn denoise_with_grid(
        &mut self,
        input: &GiDenoiseInput<'_>,
        reflectance: Option<&[[f32; 3]]>,
    ) -> Result<(GiDenoiseOutput, GiDenoiseGrid), GiDenoiseError> {
        self.run(input, reflectance, None, true)
    }

    /// [`Self::denoise_retraced`], reading back the debug grid beside the output: with
    /// [`GiDenoiseSettings::confidence`] on the grid has the confidence tile.
    ///
    /// # Errors
    ///
    /// As [`Self::denoise_retraced`].
    pub fn denoise_retraced_with_grid(
        &mut self,
        input: &GiDenoiseInput<'_>,
        reflectance: Option<&[[f32; 3]]>,
        retrace: &[GiRetraceSample],
    ) -> Result<(GiDenoiseOutput, GiDenoiseGrid), GiDenoiseError> {
        self.run(input, reflectance, Some(retrace), true)
    }

    fn run(
        &mut self,
        input: &GiDenoiseInput<'_>,
        reflectance: Reflectance<'_>,
        retrace: Option<&[GiRetraceSample]>,
        with_grid: bool,
    ) -> Result<(GiDenoiseOutput, GiDenoiseGrid), GiDenoiseError> {
        let _span = tracing::trace_span!("gi_denoise_gpu").entered();
        let pixels = input.check()?;
        input.check_reflectance(reflectance)?;
        let (width, height) = (input.width, input.height);
        let retrace = retrace.filter(|_| self.settings.confidence);
        if let Some(retrace) = retrace {
            super::confidence::check_samples(&self.settings, width, height, retrace)?;
        }
        self.ensure_buffers(width, height)?;
        let demodulated = reflectance.is_some();
        if self.demodulated != demodulated {
            self.has_history = false;
            self.demodulated = demodulated;
        }
        let Some(buffers) = self.buffers.as_ref() else {
            return Err(GiDenoiseError::Gpu("buffers were not created".into()));
        };

        let mut packed = Vec::with_capacity(pixels * INPUT_SLOTS as usize);
        for (i, ((c, g), m)) in input.noisy.iter().zip(input.guide).zip(input.motion).enumerate() {
            let r = reflectance.map_or([0.0; 3], |r| floored(r[i]));
            packed.push([c[0], c[1], c[2], r[0]]);
            packed.push(*g);
            packed.push([m[0], m[1], r[1], r[2]]);
        }
        let queue = &self.device.queue;
        queue.write_buffer(&buffers.input, 0, bytemuck::cast_slice(&packed));
        // The samples belong to the previous frame: without a history there is nothing they could
        // shorten.
        let confident = retrace.filter(|_| self.has_history);
        if let (Some(retrace), Some(cells)) = (confident, buffers.cells.as_ref()) {
            let samples: Vec<[f32; 4]> = retrace
                .iter()
                .map(|r| {
                    let stored = if r.is_some() { r.stored } else { -1.0 };
                    [stored, r.retraced, r.pixel[0] as f32, r.pixel[1] as f32]
                })
                .collect();
            queue.write_buffer(cells, 0, bytemuck::cast_slice(&samples));
        }
        let confidence_passes = self.settings.confidence_passes;

        let iterations = self.settings.atrous_iterations;
        let store_first = self.settings.history_from_first_pass && iterations > 0;
        let mut flags = 0;
        if self.has_history {
            flags |= FLAG_HISTORY;
        }
        if store_first {
            flags |= FLAG_STORE_FIRST_PASS;
        }
        if demodulated {
            flags |= FLAG_DEMODULATE;
        }
        if confident.is_some() {
            flags |= FLAG_CONFIDENCE;
        }
        let mut param_bytes = vec![0u8; (self.param_stride * PARAM_SLOTS) as usize];
        let mut write_slot = |slot: u64, p: ParamsGpu| {
            let start = (slot * self.param_stride) as usize;
            param_bytes[start..start + size_of::<ParamsGpu>()].copy_from_slice(bytemuck::bytes_of(&p));
        };
        write_slot(0, ParamsGpu::new(&self.settings, width, height, 1, flags));
        for k in 0..iterations {
            let spacing = 1 << k;
            write_slot(
                u64::from(k) + 1,
                ParamsGpu::new(&self.settings, width, height, spacing, flags),
            );
        }
        for k in 0..confidence_passes {
            write_slot(
                u64::from(CONFIDENCE_PARAM_SLOT + k),
                ParamsGpu::new(&self.settings, width, height, 1, flags).confidence_pass(k),
            );
        }
        queue.write_buffer(&self.params, 0, &param_bytes);
        let grid = if with_grid {
            let d = self.device.tracked();
            let tiles = self.grid.get_or_insert_with(|| GridTiles::new(&d));
            let sources = GridSources {
                input: &buffers.input,
                acc: &buffers.acc,
                ping: &buffers.ping,
                pong: &buffers.pong,
                generation: self.builds,
                size: (width, height),
                settings: &self.settings,
                demodulated,
                cells: buffers.cells.as_ref().map(|buffer| GridCells {
                    buffer,
                    live: confident.is_some(),
                }),
            };
            tiles.prepare(&d, &self.device.tracked_queue(), sources);
            Some(&*tiles)
        } else {
            None
        };

        let groups = (width.div_ceil(WORKGROUP), height.div_ceil(WORKGROUP));
        let side = self.settings.antilag_block;
        let square_groups = (
            width.div_ceil(side).div_ceil(WORKGROUP),
            height.div_ceil(side).div_ceil(WORKGROUP),
        );
        let slot_offset = |slot: u32| (u64::from(slot) * self.param_stride) as u32;
        let mut encoder = self
            .device
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("gi denoise"),
            });
        let stamps = self.stamps.as_ref();
        if confident.is_some() {
            // The confidence cells from the retraced samples, before the temporal pass reads
            // them. A pass of their own, so their GPU time is measured apart from the filter's.
            let mut pass = encoder.counted_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("gi denoise confidence"),
                timestamp_writes: stamps.map(|s| s.around(0)),
            });
            let (cols, rows) = confidence_cells(width, height, self.settings.confidence_divisor);
            let cell_groups = (cols.div_ceil(WORKGROUP), rows.div_ceil(WORKGROUP));
            pass.counted_set_bind_group(0, &buffers.to_ping, &[slot_offset(0)]);
            pass.counted_set_pipeline(&self.confidence_init);
            pass.counted_dispatch(cell_groups.0, cell_groups.1, 1);
            pass.counted_set_pipeline(&self.confidence_filter);
            for k in 0..confidence_passes {
                let slot = slot_offset(CONFIDENCE_PARAM_SLOT + k);
                pass.counted_set_bind_group(0, &buffers.to_ping, &[slot]);
                pass.counted_dispatch(cell_groups.0, cell_groups.1, 1);
            }
        }
        {
            let mut pass = encoder.counted_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("gi denoise"),
                timestamp_writes: stamps.map(|s| s.around(2)),
            });
            // Reproject, anti-lag, temporal and variance: the variance pass writes ping.
            pass.counted_set_bind_group(0, &buffers.to_ping, &[slot_offset(0)]);
            pass.counted_set_pipeline(&self.reproject);
            pass.counted_dispatch(groups.0, groups.1, 1);
            pass.counted_set_pipeline(&self.antilag);
            pass.counted_dispatch(square_groups.0, square_groups.1, 1);
            pass.counted_set_pipeline(&self.temporal);
            pass.counted_dispatch(groups.0, groups.1, 1);
            if let Some(grid) = grid {
                grid.record(&mut pass, GridStage::Temporal);
                pass.counted_set_bind_group(0, &buffers.to_ping, &[slot_offset(0)]);
            }
            pass.counted_set_pipeline(&self.variance);
            pass.counted_dispatch(groups.0, groups.1, 1);
            if let Some(grid) = grid {
                grid.record(&mut pass, GridStage::Variance);
            }
            // À-trous: ping -> pong on even passes, pong -> ping on odd ones.
            pass.counted_set_pipeline(&self.atrous);
            for k in 0..iterations {
                let bind_group = if k.is_multiple_of(2) {
                    &buffers.to_pong
                } else {
                    &buffers.to_ping
                };
                pass.counted_set_bind_group(0, bind_group, &[slot_offset(k + 1)]);
                pass.counted_dispatch(groups.0, groups.1, 1);
                if k == 0 && store_first {
                    // `to_ping` reads pong, the first pass's output, as `src`.
                    pass.counted_set_bind_group(0, &buffers.to_ping, &[slot_offset(0)]);
                    pass.counted_set_pipeline(&self.store);
                    pass.counted_dispatch(groups.0, groups.1, 1);
                    pass.counted_set_pipeline(&self.atrous);
                }
                if let Some(grid) = grid {
                    grid.record(&mut pass, GridStage::Pass(k));
                    pass.counted_set_pipeline(&self.atrous);
                }
            }
            if !store_first {
                pass.counted_set_bind_group(0, &buffers.to_ping, &[slot_offset(0)]);
                pass.counted_set_pipeline(&self.store);
                pass.counted_dispatch(groups.0, groups.1, 1);
            }
            if demodulated {
                // The group whose `dst` is the buffer the last pass wrote.
                let bind_group = if iterations.is_multiple_of(2) {
                    &buffers.to_ping
                } else {
                    &buffers.to_pong
                };
                pass.counted_set_bind_group(0, bind_group, &[slot_offset(0)]);
                pass.counted_set_pipeline(&self.remodulate);
                pass.counted_dispatch(groups.0, groups.1, 1);
            }
            if let Some(grid) = grid {
                grid.record(&mut pass, GridStage::Output);
            }
        }
        let result = if iterations.is_multiple_of(2) {
            &buffers.ping
        } else {
            &buffers.pong
        };
        let color_bytes = pixels as u64 * VEC4;
        let acc_bytes = pixels as u64 * ACC_SLOTS * VEC4;
        let grid_buffer = grid.and_then(GridTiles::grid).map(|(buffer, _)| buffer);
        let grid_bytes = grid_buffer.map_or(0, wgpu::Buffer::size);
        // Both timestamp pairs ride at the end of the readback; an unwritten pair is never
        // resolved, and its stale bytes are not read.
        let stamp_bytes = stamps.map_or(0, |_| 2 * STAMP_PAIR_BYTES);
        let staging = self.device.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("gi denoise readback"),
            size: color_bytes + acc_bytes + grid_bytes + stamp_bytes,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        if let Some(s) = stamps {
            let tail = color_bytes + acc_bytes + grid_bytes;
            let second = wgpu::QUERY_RESOLVE_BUFFER_ALIGNMENT;
            if confident.is_some() {
                encoder.resolve_query_set(&s.set, 0..2, &s.resolve, 0);
            }
            encoder.resolve_query_set(&s.set, 2..4, &s.resolve, second);
            encoder.copy_buffer_to_buffer(&s.resolve, 0, &staging, tail, STAMP_PAIR_BYTES);
            encoder.copy_buffer_to_buffer(
                &s.resolve,
                second,
                &staging,
                tail + STAMP_PAIR_BYTES,
                STAMP_PAIR_BYTES,
            );
        }
        encoder.copy_buffer_to_buffer(result, 0, &staging, 0, color_bytes);
        encoder.copy_buffer_to_buffer(&buffers.acc, 0, &staging, color_bytes, acc_bytes);
        if let Some(buffer) = grid_buffer {
            encoder.copy_buffer_to_buffer(buffer, 0, &staging, color_bytes + acc_bytes, grid_bytes);
        }
        queue.submit([encoder.finish()]);

        let floats = read_floats(&self.device, &staging)?;
        let (floats, stamp_words) = floats.split_at(floats.len() - (stamp_bytes / 4) as usize);
        let gpu_time = stamps.and_then(|_| {
            let period = queue.get_timestamp_period();
            let (first, second) = stamp_words.split_at(stamp_words.len() / 2);
            Some(GiDenoiseGpuTime {
                confidence_ms: confident.and_then(|_| stamp_ms(first, period)),
                denoise_ms: stamp_ms(second, period)?,
            })
        });
        let (color_part, rest) = floats.split_at(pixels * 4);
        let (acc_part, grid_part) = rest.split_at(pixels * 4 * ACC_SLOTS as usize);
        let (color_px, _) = color_part.as_chunks::<4>();
        let (acc_px, _) = acc_part.as_chunks::<12>();
        let out = GiDenoiseOutput {
            color: color_px.iter().map(|v| [v[0], v[1], v[2]]).collect(),
            variance: color_px.iter().map(|v| v[3]).collect(),
            history_len: acc_px.iter().map(|v| v[3]).collect(),
        };
        let image = grid.map_or_else(GiDenoiseGrid::default, |tiles| tiles.image(grid_part));
        self.confidence = confident.map(|_| ConfidenceRun {
            width,
            height,
            divisor: self.settings.confidence_divisor,
            passes: confidence_passes,
            sensitivity: self.settings.confidence_sensitivity,
        });
        self.gpu_time = gpu_time;
        self.has_history = true;
        self.frames += 1;
        Ok((out, image))
    }

    /// Buffer bytes the denoiser holds on the GPU at a `width × height` frame: input,
    /// history, temporal and the two ping-pong buffers (176 bytes per pixel) and the anti-lag
    /// squares (16 bytes per 2×2 pixels). [`GiDenoiseSettings::confidence`], off by default, holds
    /// 48 bytes more per confidence cell.
    #[must_use]
    pub fn gpu_bytes(width: u32, height: u32) -> u64 {
        u64::from(width) * u64::from(height) * (INPUT_SLOTS + HISTORY_SLOTS + ACC_SLOTS + 2) * VEC4
            + u64::from(width.div_ceil(2)) * u64::from(height.div_ceil(2)) * VEC4
    }
}

/// Rust and WGSL struct rows of this module (`shader_contract`, ADR-3002).
pub(crate) fn contract_rows() -> Vec<crate::ContractRow> {
    let row = |file: &'static str| {
        crate::contract_row!(
            file,
            "Params",
            ParamsGpu {
                size,
                temporal,
                edge,
                extra,
                antilag,
                fast,
                confidence
            }
        )
    };
    vec![row("gi_denoise.wgsl"), row("gi_confidence.wgsl")]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn params_match_the_shader_layout() {
        // Seven vec4s; the uniform slot stride rounds up to the offset alignment.
        assert_eq!(size_of::<ParamsGpu>(), 112);
        // Input 3, history 3, temporal 3 and the ping-pong pair: 11 vec4s per pixel; three vec4s
        // per confidence cell.
        assert_eq!(confidence_bytes(64, 48, 5), 13 * 10 * 48);
        assert_eq!(GiDenoiseGpu::gpu_bytes(64, 48), 64 * 48 * 176 + 32 * 24 * 16);
        let s = GiDenoiseSettings::default();
        let p = ParamsGpu::new(&s, 64, 48, 1, FLAG_CONFIDENCE).confidence_pass(3);
        assert_eq!(p.confidence, [5.0, 13.0, 10.0, 3.0]);
        assert_eq!(p.extra[3], s.confidence_sensitivity);
        assert_eq!(PARAM_SLOTS, 1 + 6 + 6);
    }

    #[test]
    fn the_shader_parses_and_validates() {
        // The denoiser alone (the shader scan compiles it that way), then with the confidence
        // passes behind it, as the pipelines do.
        let alone = include_str!("../../shaders/gi_denoise.wgsl");
        let alone = naga::front::wgsl::parse_str(alone).expect("gi_denoise.wgsl parses");
        let mut validator = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::all(),
        );
        validator.validate(&alone).expect("gi_denoise.wgsl validates");
        let module = naga::front::wgsl::parse_str(MODULE_SOURCE).expect("gi_confidence.wgsl parses");
        let _info = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::all(),
        )
        .validate(&module)
        .expect("gi_confidence.wgsl validates");
        for entry in [
            "reproject",
            "antilag",
            "temporal",
            "variance",
            "atrous",
            "store_history",
            "remodulate",
            "confidence_init",
            "confidence_filter",
        ] {
            assert!(
                module.entry_points.iter().any(|e| e.name == entry),
                "entry point {entry}"
            );
        }
    }
}
