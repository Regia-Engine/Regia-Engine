// SPDX-License-Identifier: MPL-2.0
//! Compute solver of the shallow-water window (spec 148). The step is the one in `cpu.rs`.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use bytemuck::{Pod, Zeroable};
use regia_render::{RenderDevice, RenderError};
use serde::Serialize;

use super::coupling::{CouplingParams, LEDGER_SLOTS};
use super::sediment_gpu::SedimentGpu;
use super::{
    COURANT, DRY_DEPTH, FLUX_WEIGHT, GRAVITY, Ground, MAX_FRAME_SECONDS, MAX_SOURCES, OPEN_SLOPE_WEIGHT,
    ShallowBorder, ShallowBudget, ShallowDisc, ShallowSea, ShallowSurface, ShallowWaterConfig,
    ShallowWaterError, ShallowWaterStats, ShallowWindow, SubstepPlan, entry_level,
};
use crate::SwashBedSource;

const SHADER_NAME: &str = "shallow_water.wgsl";
const SHADER: &str = include_str!("shallow_water.wgsl");
const WORKGROUP: u32 = 8;
/// Bytes of a `cells` or `flux` element.
const TEXEL: u64 = 16;
/// Bytes of a `ground` element.
const GROUND_TEXEL: u64 = 8;
/// Ledger units per meter of depth.
const LEDGER_UNIT: f64 = 268_435_456.0;
/// Offset of the ledger in the counters.
const LEDGER_OFFSET: u64 = std::mem::offset_of!(Counters, ledger) as u64;
const COUNTER_BYTES: u64 = std::mem::size_of::<Counters>() as u64;
const COUPLING_BYTES: u64 = std::mem::size_of::<CouplingParams>() as u64;
/// Uniform slots: a plain substep, the frame's last substep (it measures), and a window move.
const SLOTS: u64 = 3;
const SLOT_STEP: u64 = 0;
const SLOT_LAST: u64 = 1;
const SLOT_REBASE: u64 = 2;
/// The depth from the GPU is a few frames old; this much more is assumed when choosing substeps.
const DEPTH_MARGIN: f32 = 1.25;

/// `ShallowParams` in the shader.
#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
struct Params {
    grid: [i32; 4],
    flags: [u32; 4],
    timing: [f32; 4],
    limits: [f32; 4],
    physics: [f32; 4],
    border_kind: [u32; 4],
    border_level: [f32; 4],
    sources: [[f32; 4]; MAX_SOURCES],
}

/// `ShallowCounters` in the shader.
#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
struct Counters {
    max_depth: u32,
    limited_faces: u32,
    ledger: [u32; 2 * LEDGER_SLOTS],
}

impl Counters {
    /// Depth changes summed over the cells (m).
    fn ledger(&self) -> [f64; LEDGER_SLOTS] {
        std::array::from_fn(|slot| {
            let [low, high] = [self.ledger[2 * slot], self.ledger[2 * slot + 1]];
            ((u64::from(high) << 32) | u64::from(low)).cast_signed() as f64 / LEDGER_UNIT
        })
    }
}

const MAP_IDLE: u8 = 0;
const MAP_WAITING: u8 = 1;
const MAP_READY: u8 = 2;
const MAP_FAILED: u8 = 3;

/// Contents of the solver's buffers.
#[derive(Debug, Clone)]
pub struct ShallowReadback {
    /// Ground above the datum, depth, and velocity along X and Z of every cell, row by row along +Z.
    pub cells: Vec<[f32; 4]>,
    /// Outflow of every cell to −X, +X, −Z and +Z (m²/s). A negative slot on the window's border is inflow.
    pub flux: Vec<[f32; 4]>,
    /// Where the water came from and went since the depths were last set.
    pub budget: ShallowBudget,
}

/// GPU cost of the solver, from [`ShallowWaterGpu::measure_cost`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct ShallowWaterCost {
    /// Cells per side.
    pub size: u32,
    /// Substeps in each measured frame.
    pub substeps: u32,
    /// Measured frames.
    pub frames: u32,
    /// Median GPU time of one frame (ms); `None` without timestamp queries.
    pub compute_ms: Option<f64>,
    /// GPU memory (bytes).
    pub gpu_bytes: u64,
}

struct Pipelines {
    step_layout: wgpu::BindGroupLayout,
    move_cells_layout: wgpu::BindGroupLayout,
    move_flux_layout: wgpu::BindGroupLayout,
    couple_layout: wgpu::BindGroupLayout,
    step_flux: wgpu::ComputePipeline,
    step_depth: wgpu::ComputePipeline,
    rebase_cells: wgpu::ComputePipeline,
    rebase_flux: wgpu::ComputePipeline,
    couple: wgpu::ComputePipeline,
    refresh_ground: wgpu::ComputePipeline,
}

impl Pipelines {
    fn new(device: &wgpu::Device) -> Result<Self, RenderError> {
        let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let uniform = wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: true,
                min_binding_size: wgpu::BufferSize::new(std::mem::size_of::<Params>() as u64),
            },
            count: None,
        };
        let storage = |binding, read_only| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Storage { read_only },
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        };
        let coupling = wgpu::BindGroupLayoutEntry {
            binding: 6,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: wgpu::BufferSize::new(COUPLING_BYTES),
            },
            count: None,
        };
        let layout = |label, entries: &[wgpu::BindGroupLayoutEntry]| {
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some(label),
                entries,
            })
        };
        let (cells, flux, result) = (storage(1, true), storage(2, true), storage(3, false));
        let (counters, ground) = (storage(4, false), storage(5, true));
        let step_layout = layout(
            "shallow water step",
            &[uniform, cells, flux, result, counters, coupling],
        );
        let move_cells_layout = layout(
            "shallow water move cells",
            &[uniform, cells, result, counters, ground],
        );
        let move_flux_layout = layout("shallow water move flux", &[uniform, flux, result]);
        let couple_layout = layout(
            "shallow water couple",
            &[uniform, result, counters, ground, coupling],
        );
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some(SHADER_NAME),
            source: regia_render::wgsl_source(SHADER),
        });
        let pipeline = |entry: &str, layout: &wgpu::BindGroupLayout| {
            let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some(entry),
                bind_group_layouts: &[Some(layout)],
                immediate_size: 0,
            });
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(entry),
                layout: Some(&layout),
                module: &module,
                entry_point: Some(entry),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                cache: None,
            })
        };
        let pipelines = Self {
            step_flux: pipeline("step_flux", &step_layout),
            step_depth: pipeline("step_depth", &step_layout),
            rebase_cells: pipeline("rebase_cells", &move_cells_layout),
            rebase_flux: pipeline("rebase_flux", &move_flux_layout),
            couple: pipeline("couple", &couple_layout),
            refresh_ground: pipeline("refresh_ground", &couple_layout),
            step_layout,
            move_cells_layout,
            move_flux_layout,
            couple_layout,
        };
        match regia_core::tasks::block_on(scope.pop()) {
            Some(error) => Err(RenderError::Shader(format!("{SHADER_NAME}: {error}"))),
            None => Ok(pipelines),
        }
    }
}

/// A bind group entry that covers all of `buffer`.
pub(super) fn whole_entry(binding: u32, buffer: &wgpu::Buffer) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: buffer.as_entire_binding(),
    }
}

/// A copy of the cells and the counters on its way back from the GPU.
struct Mirror {
    buffer: wgpu::Buffer,
    state: Arc<AtomicU8>,
    window: ShallowWindow,
    tick: u64,
    /// The depths were set again after the copy.
    stale: bool,
}

/// The shallow-water solver in compute, over a window that follows the camera.
///
/// Visual only, like the rest of [this module](super): its result differs between graphics cards and frame rates
/// and must never reach lockstep or replicated state.
///
/// Every method that changes the water submits its own commands.
pub struct ShallowWaterGpu {
    device: RenderDevice,
    config: ShallowWaterConfig,
    ground: Ground,
    pipelines: Pipelines,
    uniforms: wgpu::Buffer,
    slot_stride: u64,
    cells: [wgpu::Buffer; 2],
    flux: [wgpu::Buffer; 2],
    ground_buffer: wgpu::Buffer,
    counters: wgpu::Buffer,
    counters_map: wgpu::Buffer,
    coupling: wgpu::Buffer,
    map_state: Arc<AtomicU8>,
    /// `[from]`: flux pass and depth pass that read copy `from`.
    step_groups: [[wgpu::BindGroup; 2]; 2],
    /// `[from]`: cells and flux of a window move that reads copy `from`.
    rebase_groups: [[wgpu::BindGroup; 2]; 2],
    /// `[current]`: passes that change the cells in place.
    couple_groups: [wgpu::BindGroup; 2],
    /// Which copy of `cells` and `flux` is current.
    current: usize,
    stats: ShallowWaterStats,
    /// Counter value at the last readback. The shader's counter wraps, so only differences are used.
    limited_seen: u32,
    /// Depth the CPU put in the window since the pending readback started; 0 when none.
    known_depth: f32,
    /// `known_depth` that the pending readback already covers.
    covered_depth: bool,
    sea: Option<ShallowSea>,
    discs: Vec<ShallowDisc>,
    /// The ground below the coupled sea has been filled.
    sea_filled: bool,
    /// The seepage rates changed since the ground was read.
    soak_stale: bool,
    /// Summed depth when the ledger was cleared (m).
    start: f64,
    mirror: Option<Mirror>,
    sediment: Option<SedimentGpu>,
    /// The most recent asynchronous copy, paired with the surface at the same tick.
    sediment_copy: Option<super::SedimentLayer>,
}

impl std::fmt::Debug for ShallowWaterGpu {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShallowWaterGpu")
            .field("window", &self.ground.window)
            .field("stats", &self.stats)
            .finish_non_exhaustive()
    }
}

impl ShallowWaterGpu {
    /// Whether a device with `limits` can run a window of `size` cells per side.
    ///
    /// # Errors
    /// [`ShallowWaterError::Unsupported`] names the limit that is too low.
    pub fn supported(limits: &wgpu::Limits, size: u32) -> Result<(), ShallowWaterError> {
        let need = |name: &str, has: u64, wants: u64| {
            if has >= wants {
                Ok(())
            } else {
                Err(ShallowWaterError::Unsupported(format!(
                    "{name} is {has}, {wants} is needed"
                )))
            }
        };
        let bytes = u64::from(size) * u64::from(size) * TEXEL;
        need(
            "max_storage_buffers_per_shader_stage",
            limits.max_storage_buffers_per_shader_stage.into(),
            4,
        )?;
        need(
            "max_compute_invocations_per_workgroup",
            limits.max_compute_invocations_per_workgroup.into(),
            u64::from(WORKGROUP * WORKGROUP),
        )?;
        need(
            "max_compute_workgroups_per_dimension",
            limits.max_compute_workgroups_per_dimension.into(),
            u64::from(size.div_ceil(WORKGROUP)),
        )?;
        need(
            "max_storage_buffer_binding_size",
            limits.max_storage_buffer_binding_size,
            bytes,
        )?;
        need("max_buffer_size", limits.max_buffer_size, bytes)
    }

    /// A window around `center` (world X and Z) over `bed`, at rest.
    ///
    /// # Errors
    /// [`ShallowWaterError`] for a bad setting, a device that is too small, or a failed pipeline.
    pub fn new(
        device: &RenderDevice,
        config: ShallowWaterConfig,
        center: [f32; 2],
        bed: &dyn SwashBedSource,
    ) -> Result<Self, ShallowWaterError> {
        config.validate()?;
        let gpu = &device.device;
        Self::supported(&gpu.limits(), config.size)?;
        let pipelines = Pipelines::new(gpu)?;
        let ground = Ground::new(center, &config, bed);
        let cells_len = ground.cells.len() as u64;
        let buffer = |label, size, usage| {
            gpu.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size,
                usage,
                mapped_at_creation: false,
            })
        };
        let state = wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC | wgpu::BufferUsages::COPY_DST;
        let cells = [0, 1].map(|_| buffer("shallow water cells", cells_len * TEXEL, state));
        let flux = [0, 1].map(|_| buffer("shallow water flux", cells_len * TEXEL, state));
        let ground_buffer = buffer(
            "shallow water ground",
            cells_len * GROUND_TEXEL,
            wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        );
        let counters = buffer("shallow water counters", COUNTER_BYTES, state);
        let counters_map = buffer(
            "shallow water counters readback",
            COUNTER_BYTES,
            wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        );
        let params_bytes = std::mem::size_of::<Params>() as u64;
        let slot_stride = params_bytes
            .next_multiple_of(u64::from(gpu.limits().min_uniform_buffer_offset_alignment).max(256));
        let uniforms = buffer(
            "shallow water params",
            slot_stride * SLOTS,
            wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        );
        let coupling = buffer(
            "shallow water coupling",
            COUPLING_BYTES,
            wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        );
        let group = |layout: &wgpu::BindGroupLayout, buffers: &[(u32, &wgpu::Buffer)]| {
            let mut entries = vec![wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer: &uniforms,
                    offset: 0,
                    size: wgpu::BufferSize::new(params_bytes),
                }),
            }];
            entries.extend(
                buffers
                    .iter()
                    .map(|(binding, buffer)| whole_entry(*binding, buffer)),
            );
            gpu.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("shallow water"),
                layout,
                entries: &entries,
            })
        };
        let step_groups = [0, 1].map(|from| {
            let to = 1 - from;
            let step = |flux_from: usize, out: &wgpu::Buffer| {
                let buffers = [
                    (1, &cells[from]),
                    (2, &flux[flux_from]),
                    (3, out),
                    (4, &counters),
                    (6, &coupling),
                ];
                group(&pipelines.step_layout, &buffers)
            };
            [step(from, &flux[to]), step(to, &cells[to])]
        });
        let rebase_groups = [0, 1].map(|from| {
            let to = 1 - from;
            [
                group(
                    &pipelines.move_cells_layout,
                    &[
                        (1, &cells[from]),
                        (3, &cells[to]),
                        (4, &counters),
                        (5, &ground_buffer),
                    ],
                ),
                group(&pipelines.move_flux_layout, &[(2, &flux[from]), (3, &flux[to])]),
            ]
        });
        let couple_groups = [0, 1].map(|at| {
            group(
                &pipelines.couple_layout,
                &[
                    (3, &cells[at]),
                    (4, &counters),
                    (5, &ground_buffer),
                    (6, &coupling),
                ],
            )
        });
        let sediment = config
            .sediment
            .enabled
            .then(|| SedimentGpu::new(device, &cells, ground.window, &config.sediment, bed))
            .transpose()?;
        let mut solver = Self {
            sediment,
            sediment_copy: None,
            device: device.clone(),
            config,
            ground,
            pipelines,
            uniforms,
            slot_stride,
            cells,
            flux,
            ground_buffer,
            counters,
            counters_map,
            coupling,
            map_state: Arc::new(AtomicU8::new(MAP_IDLE)),
            step_groups,
            rebase_groups,
            couple_groups,
            current: 0,
            stats: ShallowWaterStats::default(),
            limited_seen: 0,
            known_depth: 0.0,
            covered_depth: false,
            sea: None,
            discs: Vec::new(),
            sea_filled: false,
            soak_stale: false,
            start: 0.0,
            mirror: None,
        };
        solver.upload_ground(0, solver.config.size);
        let rest_level = solver.config.rest_level;
        solver.upload_depths(|ground, at| ground.rest_depth(at, rest_level));
        Ok(solver)
    }

    /// Position of the window.
    #[must_use]
    pub fn window(&self) -> ShallowWindow {
        self.ground.window
    }

    /// The configuration in effect.
    #[must_use]
    pub fn config(&self) -> &ShallowWaterConfig {
        &self.config
    }

    /// Counters since the start. The depth and the limited faces are a few frames old.
    #[must_use]
    pub fn stats(&self) -> ShallowWaterStats {
        self.stats
    }

    /// GPU memory held by the solver (bytes).
    #[must_use]
    pub fn gpu_bytes(&self) -> u64 {
        [
            &self.uniforms,
            &self.cells[0],
            &self.cells[1],
            &self.flux[0],
            &self.flux[1],
            &self.ground_buffer,
            &self.counters,
            &self.counters_map,
            &self.coupling,
        ]
        .into_iter()
        .chain(self.mirror.as_ref().map(|mirror| &mirror.buffer))
        .map(wgpu::Buffer::size)
        .sum::<u64>()
            + self.sediment.as_ref().map_or(0, SedimentGpu::bytes)
    }

    /// Current sediment storage, in the same order as the water cells.
    pub(super) fn sediment_buffer(&self) -> Option<&wgpu::Buffer> {
        self.sediment.as_ref().map(|s| &s.buffers[self.current])
    }

    /// Snapshot paired with the most recent asynchronous surface readback.
    #[must_use]
    pub fn sediment_copy(&self) -> Option<&super::SedimentLayer> {
        self.sediment_copy.as_ref()
    }

    /// Waits for a snapshot of the live sediment for inspection or an explicit edit.
    ///
    /// # Errors
    /// Returns the device or mapping error if the copy fails.
    pub fn read_sediment(&self) -> Result<Option<super::SedimentLayer>, RenderError> {
        let Some(buffer) = self.sediment_buffer() else {
            return Ok(None);
        };
        let staging = self.device.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("sediment readback"),
            size: buffer.size(),
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut encoder = self.encoder("sediment readback");
        encoder.copy_buffer_to_buffer(buffer, 0, &staging, 0, buffer.size());
        self.device.queue.submit([encoder.finish()]);
        let bytes = map_and_read(&self.device.device, &staging)?;
        Ok(Some(super::SedimentLayer {
            window: self.window(),
            cells: bytemuck::pod_collect_to_vec(&bytes),
        }))
    }

    /// Consumes a baked layer so its offsets cannot be applied twice.
    pub fn clear_sediment(&mut self) {
        if let Some(buffer) = self.sediment_buffer() {
            let mut encoder = self.encoder("clear sediment");
            encoder.clear_buffer(buffer, 0, None);
            self.device.queue.submit([encoder.finish()]);
            self.sediment_copy = None;
            self.mirror = None;
            if let Some(sediment) = &mut self.sediment {
                sediment.discard_digs();
            }
        }
    }

    /// The current cells: ground above the datum, depth, and velocity along X and Z as `vec4<f32>`, row by row
    /// along +Z. Which buffer it is changes with every substep and window move, so ask again each frame.
    #[must_use]
    pub fn cells_buffer(&self) -> &wgpu::Buffer {
        &self.cells[self.current]
    }

    /// Applies friction, borders, sources, coupling, sediment and the substep cap to the running window.
    /// Enabling sediment or changing materials uses the fallback material. Use
    /// [`Self::retune_with_bed`] to sample spatial material overrides at the same time.
    ///
    /// # Errors
    /// Returns an error for invalid settings or a device failure while enabling sediment.
    pub fn retune(&mut self, config: &ShallowWaterConfig) -> Result<bool, ShallowWaterError> {
        self.retune_with_bed(config, &crate::AnalyticBed::new(|_, _| 0.0))
    }

    /// Applies the new settings and samples changed sediment materials from `bed`. Returns
    /// `false` and changes nothing when the size, the cell or the rest level differ: that takes a new solver.
    ///
    /// # Errors
    /// Returns an error for invalid settings or a device failure while enabling sediment.
    pub fn retune_with_bed(
        &mut self,
        config: &ShallowWaterConfig,
        bed: &dyn SwashBedSource,
    ) -> Result<bool, ShallowWaterError> {
        config.validate()?;
        let same_window = config.size == self.config.size
            && config.cell_size == self.config.cell_size
            && config.rest_level == self.config.rest_level;
        if same_window && self.config != *config {
            if config.sediment.enabled != self.config.sediment.enabled {
                self.sediment = config
                    .sediment
                    .enabled
                    .then(|| {
                        SedimentGpu::new(&self.device, &self.cells, self.window(), &config.sediment, bed)
                    })
                    .transpose()?;
                self.sediment_copy = None;
                self.mirror = None;
            } else if let Some(sediment) = &mut self.sediment
                && (config.sediment.material != self.config.sediment.material
                    || config.sediment.layers != self.config.sediment.layers)
            {
                let size = config.size;
                sediment.sample(
                    &self.device.queue,
                    self.ground.window,
                    &config.sediment,
                    bed,
                    [0, 0, size, size],
                );
            }
            self.soak_stale |= !config.coupling.same_soak(&self.config.coupling);
            self.config.clone_from(config);
        }
        Ok(same_window)
    }

    /// Sets every depth from its cell index and stops all flow. Negative and non-finite depths count as 0.
    pub fn set_depths(&mut self, depth: impl Fn(u32, u32) -> f32) {
        let size = self.config.size as usize;
        self.upload_depths(|_, at| {
            let d = depth((at % size) as u32, (at / size) as u32);
            if d.is_finite() { d.max(0.0) } else { 0.0 }
        });
    }

    fn upload_depths(&mut self, depth: impl Fn(&Ground, usize) -> f32) {
        let cells: Vec<[f32; 4]> = (self.ground.cells.iter().enumerate())
            .map(|(at, ground)| [ground[0], depth(&self.ground, at), 0.0, 0.0])
            .collect();
        let deepest = cells.iter().map(|cell| cell[1]).fold(0.0, f32::max);
        self.learn_depth(deepest);
        self.stats.max_depth = deepest;
        self.start = cells.iter().map(|cell| f64::from(cell[1])).sum();
        if let Some(mirror) = &mut self.mirror {
            mirror.stale = true;
        }
        let queue = &self.device.queue;
        queue.write_buffer(&self.cells[self.current], 0, bytemuck::cast_slice(&cells));
        let mut encoder = self.encoder("shallow water reset");
        encoder.clear_buffer(&self.flux[self.current], 0, None);
        encoder.clear_buffer(&self.counters, LEDGER_OFFSET, None);
        self.device.queue.submit([encoder.finish()]);
    }

    /// Uploads the ground of the cell rows `first..end`.
    fn upload_ground(&self, first: u32, end: u32) {
        let size = self.config.size as usize;
        let rows = &self.ground.cells[first as usize * size..end as usize * size];
        let offset = u64::from(first) * size as u64 * GROUND_TEXEL;
        self.device
            .queue
            .write_buffer(&self.ground_buffer, offset, bytemuck::cast_slice(rows));
    }

    /// Still level of the sea beside the window (m); `None` without one.
    #[must_use]
    pub fn sea_level(&self) -> Option<f32> {
        self.sea.as_ref().map(|sea| sea.level)
    }

    /// Sets the sea around the window, or takes it away. When the sea is coupled, the next frame after it first
    /// appears fills the ground below its level.
    pub fn set_sea(&mut self, sea: Option<ShallowSea>) {
        self.sea = sea;
    }

    /// Sets the bodies that push the water, at most [`super::MAX_DISCS`].
    pub fn set_discs(&mut self, discs: &[ShallowDisc]) {
        self.discs.clear();
        self.discs.extend_from_slice(discs);
    }

    /// Reads the ground again inside `bounds` (world `[min_x, min_z, max_x, max_z]`), or everywhere. The water
    /// keeps its volume. Returns the number of cells in the rectangle that changed.
    pub fn refresh(&mut self, bed: &dyn SwashBedSource, bounds: Option<[f32; 4]>) -> u32 {
        let changed = self.ground.refresh(&self.config, bed, bounds);
        if let Some(sediment) = &mut self.sediment
            && let Some(rect) = self.ground.sampled
        {
            sediment.sample(
                &self.device.queue,
                self.ground.window,
                &self.config.sediment,
                bed,
                rect,
            );
            sediment.dig(self.ground.dig.take());
        }
        let Some(rect) = changed else {
            return 0;
        };
        self.upload_ground(rect[1], rect[3]);
        let mut coupling = self.coupling_params([0.0, 0.0], false);
        coupling.refresh = rect.map(|cell| cell as i32);
        self.write_coupling(&coupling);
        self.write_params(SLOT_REBASE, &self.params(0.0));
        let cells = [rect[2] - rect[0], rect[3] - rect[1]];
        let mut encoder = self.encoder("shallow water ground");
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("shallow water ground"),
                timestamp_writes: None,
            });
            let slot = (SLOT_REBASE * self.slot_stride) as u32;
            pass.set_pipeline(&self.pipelines.refresh_ground);
            pass.set_bind_group(0, &self.couple_groups[self.current], &[slot]);
            pass.dispatch_workgroups(cells[0].div_ceil(WORKGROUP), cells[1].div_ceil(WORKGROUP), 1);
        }
        self.device.queue.submit([encoder.finish()]);
        let edited = cells[0] * cells[1];
        self.stats.edited_cells += u64::from(edited);
        edited
    }

    fn coupling_params(&self, times: [f32; 2], fill: bool) -> CouplingParams {
        let sea = self.sea.as_ref();
        CouplingParams::new(&self.config, &self.ground.window, sea, &self.discs, times, fill)
    }

    fn write_coupling(&self, coupling: &CouplingParams) {
        self.device
            .queue
            .write_buffer(&self.coupling, 0, bytemuck::bytes_of(coupling));
    }

    fn budget(&self, cells: &[[f32; 4]], counters: &Counters) -> ShallowBudget {
        let stored = cells.iter().map(|cell| f64::from(cell[1])).sum();
        let side = f64::from(self.config.cell_size);
        ShallowBudget::from_ledger(self.start, stored, counters.ledger(), side * side)
    }

    /// Starts a copy of the water for the CPU unless one is on its way. [`Self::take_surface`] returns it a few
    /// frames later.
    pub fn request_surface(&mut self, tick: u64) {
        let bytes = self.cells[0].size();
        if self
            .mirror
            .as_ref()
            .is_some_and(|mirror| mirror.state.load(Ordering::Acquire) != MAP_IDLE)
        {
            return;
        }
        let buffer = match self.mirror.take() {
            Some(mirror) => mirror.buffer,
            None => self.device.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("shallow water surface"),
                size: bytes + COUNTER_BYTES + self.sediment_buffer().map_or(0, wgpu::Buffer::size),
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }),
        };
        let mut encoder = self.encoder("shallow water surface");
        encoder.copy_buffer_to_buffer(&self.cells[self.current], 0, &buffer, 0, bytes);
        encoder.copy_buffer_to_buffer(&self.counters, 0, &buffer, bytes, COUNTER_BYTES);
        if let Some(layer) = self.sediment_buffer() {
            encoder.copy_buffer_to_buffer(layer, 0, &buffer, bytes + COUNTER_BYTES, bytes);
        }
        self.device.queue.submit([encoder.finish()]);
        let state = Arc::new(AtomicU8::new(MAP_WAITING));
        let shared = Arc::clone(&state);
        buffer.slice(..).map_async(wgpu::MapMode::Read, move |result| {
            let next = if result.is_ok() { MAP_READY } else { MAP_FAILED };
            shared.store(next, Ordering::Release);
        });
        self.mirror = Some(Mirror {
            buffer,
            state,
            window: self.ground.window,
            tick,
            stale: false,
        });
    }

    /// The copy that [`Self::request_surface`] started, once it has arrived.
    pub fn take_surface(&mut self) -> Option<(ShallowSurface, ShallowBudget)> {
        let mirror = self.mirror.as_ref()?;
        if mirror.state.load(Ordering::Acquire) == MAP_WAITING {
            // Only drives the callback. A lost device is reported by the renderer.
            let _ = self.device.device.poll(wgpu::PollType::Poll);
        }
        match mirror.state.load(Ordering::Acquire) {
            MAP_READY => {}
            MAP_FAILED => {
                mirror.state.store(MAP_IDLE, Ordering::Release);
                return None;
            }
            _ => return None,
        }
        let data = mirror.buffer.slice(..).get_mapped_range().ok().map(|mapped| {
            let (cells, counters) = mapped.split_at(self.cells[0].size() as usize);
            let cells: Vec<[f32; 4]> = bytemuck::pod_collect_to_vec(cells);
            let (counters, layer) = counters.split_at(COUNTER_BYTES as usize);
            let sediment = (!layer.is_empty()).then(|| super::SedimentLayer {
                window: mirror.window,
                cells: bytemuck::pod_collect_to_vec(layer),
            });
            (
                cells,
                bytemuck::pod_read_unaligned::<Counters>(counters),
                sediment,
            )
        });
        mirror.buffer.unmap();
        mirror.state.store(MAP_IDLE, Ordering::Release);
        if mirror.stale {
            return None;
        }
        let (cells, counters, sediment) = data?;
        self.sediment_copy = sediment;
        let budget = self.budget(&cells, &counters);
        let surface = ShallowSurface {
            window: mirror.window,
            cells,
            tick: mirror.tick,
        };
        Some((surface, budget))
    }

    /// The CPU put water of this depth in the window.
    fn learn_depth(&mut self, depth: f32) {
        self.known_depth = self.known_depth.max(depth);
        self.covered_depth = false;
    }

    fn encoder(&self, label: &str) -> wgpu::CommandEncoder {
        self.device
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some(label) })
    }

    fn params(&self, dt: f32) -> Params {
        let config = &self.config;
        let window = &self.ground.window;
        let speed_cap = if dt > 0.0 {
            COURANT * config.cell_size / dt
        } else {
            0.0
        };
        let entry = entry_level(config, self.sea.as_ref());
        let mut sources = [[0.0; 4]; MAX_SOURCES];
        for (slot, source) in sources.iter_mut().zip(&config.sources) {
            *slot = source.packed(window);
        }
        Params {
            grid: [config.size as i32, 0, 0, config.sources.len() as i32],
            flags: [0, u32::from(entry.is_some()), 0, 0],
            timing: [
                dt,
                config.cell_size,
                GRAVITY * config.manning * config.manning,
                speed_cap * speed_cap / GRAVITY,
            ],
            limits: [
                speed_cap,
                entry.map_or(0.0, |level| level - window.datum),
                DRY_DEPTH,
                FLUX_WEIGHT,
            ],
            physics: [GRAVITY, OPEN_SLOPE_WEIGHT, 0.0, 0.0],
            border_kind: config.borders.map(|border| match border {
                ShallowBorder::Closed => 0,
                ShallowBorder::Open => 1,
                ShallowBorder::Level(_) => 2,
            }),
            border_level: config.borders.map(|border| match border {
                ShallowBorder::Level(level) => level - window.datum,
                ShallowBorder::Closed | ShallowBorder::Open => 0.0,
            }),
            sources,
        }
    }

    fn write_params(&self, slot: u64, params: &Params) {
        self.device.queue.write_buffer(
            &self.uniforms,
            slot * self.slot_stride,
            bytemuck::bytes_of(params),
        );
    }

    fn dispatch(
        &self,
        pass: &mut wgpu::ComputePass<'_>,
        pipeline: &wgpu::ComputePipeline,
        group: &wgpu::BindGroup,
        slot: u64,
    ) {
        let groups = self.config.size.div_ceil(WORKGROUP);
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, group, &[(slot * self.slot_stride) as u32]);
        pass.dispatch_workgroups(groups, groups, 1);
    }

    /// Records `count` substeps of `dt`. The last one measures the deepest cell. With a `frame` (s), seepage and
    /// the sea's strip run first.
    fn encode_steps(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        dt: f32,
        count: u32,
        frame: Option<f32>,
        timestamps: Option<wgpu::ComputePassTimestampWrites<'_>>,
    ) {
        let mut params = self.params(dt);
        self.write_params(SLOT_STEP, &params);
        params.flags[0] = 1;
        self.write_params(SLOT_LAST, &params);
        let sea = self.config.coupling.sea && self.sea.is_some();
        let fill = frame.is_some() && sea && !self.sea_filled;
        if frame.is_some() {
            self.sea_filled = sea;
        }
        self.write_coupling(&self.coupling_params([frame.unwrap_or(0.0), dt], fill));
        let dig = self.sediment.as_mut().is_some_and(|s| {
            let bodies = if self.config.coupling.bodies {
                self.discs.as_slice()
            } else {
                &[]
            };
            s.prepare(
                &self.device.queue,
                self.ground.window,
                &self.config.sediment,
                dt,
                bodies,
            )
        });
        encoder.clear_buffer(&self.counters, 0, Some(4));
        let mut from = self.current;
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("shallow water"),
                timestamp_writes: timestamps,
            });
            if frame.is_some() && (sea || self.config.coupling.soak) {
                let group = &self.couple_groups[from];
                self.dispatch(&mut pass, &self.pipelines.couple, group, SLOT_STEP);
            }
            for i in 0..count {
                let slot = if i + 1 == count { SLOT_LAST } else { SLOT_STEP };
                let [flux, depth] = &self.step_groups[from];
                self.dispatch(&mut pass, &self.pipelines.step_flux, flux, slot);
                self.dispatch(&mut pass, &self.pipelines.step_depth, depth, slot);
                if let Some(sediment) = &self.sediment {
                    sediment.dispatch(&mut pass, self.config.size, from, dig && i == 0);
                }
                from = 1 - from;
            }
        }
        self.current = from;
        self.stats.dt = dt;
    }

    /// Runs `count` substeps of exactly `dt` seconds.
    pub fn step_fixed(&mut self, dt: f32, count: u32) {
        if count == 0 || !dt.is_finite() || dt <= 0.0 {
            return;
        }
        self.collect_counters();
        let mut encoder = self.encoder("shallow water step");
        self.encode_steps(&mut encoder, dt, count, None, None);
        self.submit_with_counters(encoder);
    }

    /// Advances by a frame, split into substeps by the stability limit.
    pub fn advance(&mut self, frame_seconds: f32) -> SubstepPlan {
        self.collect_counters();
        let mut deepest = (self.stats.max_depth * DEPTH_MARGIN).max(self.known_depth);
        if let Some(sea) = self.sea.as_ref().filter(|_| self.config.coupling.sea) {
            deepest = deepest.max(self.ground.deepest(sea.highest()));
        }
        let plan = self.config.plan(frame_seconds, deepest);
        self.stats.capped_frames += u64::from(plan.capped);
        self.stats.substeps = plan.substeps;
        if plan.substeps > 0 {
            let mut encoder = self.encoder("shallow water frame");
            let frame = frame_seconds.min(MAX_FRAME_SECONDS);
            self.encode_steps(&mut encoder, plan.dt, plan.substeps, Some(frame), None);
            self.submit_with_counters(encoder);
        }
        plan
    }

    /// Submits, and starts a readback of the counters unless one is on its way.
    fn submit_with_counters(&mut self, mut encoder: wgpu::CommandEncoder) {
        let start = self.map_state.load(Ordering::Acquire) == MAP_IDLE;
        if start {
            encoder.copy_buffer_to_buffer(&self.counters, 0, &self.counters_map, 0, COUNTER_BYTES);
        }
        self.device.queue.submit([encoder.finish()]);
        if start {
            self.covered_depth = true;
            self.map_state.store(MAP_WAITING, Ordering::Release);
            let state = Arc::clone(&self.map_state);
            self.counters_map
                .slice(..)
                .map_async(wgpu::MapMode::Read, move |result| {
                    let next = if result.is_ok() { MAP_READY } else { MAP_FAILED };
                    state.store(next, Ordering::Release);
                });
        }
    }

    /// Takes a finished counter readback, without waiting for one.
    fn collect_counters(&mut self) {
        if self.map_state.load(Ordering::Acquire) == MAP_WAITING {
            // Only drives the callback. A lost device is reported by the renderer.
            let _ = self.device.device.poll(wgpu::PollType::Poll);
        }
        match self.map_state.load(Ordering::Acquire) {
            MAP_READY => {
                let counters = self
                    .counters_map
                    .slice(..)
                    .get_mapped_range()
                    .ok()
                    .map(|mapped| bytemuck::pod_read_unaligned::<Counters>(&mapped));
                self.counters_map.unmap();
                if let Some(counters) = counters {
                    self.absorb(counters);
                    if self.covered_depth {
                        self.known_depth = 0.0;
                    }
                }
            }
            MAP_FAILED => {}
            _ => return,
        }
        self.map_state.store(MAP_IDLE, Ordering::Release);
    }

    fn absorb(&mut self, counters: Counters) {
        self.stats.max_depth = f32::from_bits(counters.max_depth);
        self.stats.limited_faces += u64::from(counters.limited_faces.wrapping_sub(self.limited_seen));
        self.limited_seen = counters.limited_faces;
    }

    /// Moves the window to `center` in whole jumps, and reads the whole bed again when `resample` is set.
    /// Cells inside both windows keep their water and flow. Returns whether anything changed.
    pub fn follow(&mut self, center: [f32; 2], bed: &dyn SwashBedSource, resample: bool) -> bool {
        let resample = std::mem::take(&mut self.soak_stale) || resample;
        let Some(shift) = self.ground.follow(center, &self.config, bed, resample) else {
            return false;
        };
        if let Some(level) = entry_level(&self.config, self.sea.as_ref()) {
            self.learn_depth(self.ground.deepest(level));
        }
        let mut params = self.params(0.0);
        params.grid[1] = shift[0];
        params.grid[2] = shift[1];
        self.write_params(SLOT_REBASE, &params);
        self.upload_ground(0, self.config.size);
        if let Some(sediment) = &mut self.sediment {
            let size = self.config.size;
            sediment.sample(
                &self.device.queue,
                self.ground.window,
                &self.config.sediment,
                bed,
                [0, 0, size, size],
            );
            sediment.prepare_move(&self.device.queue, size, shift);
        }
        let mut encoder = self.encoder("shallow water move");
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("shallow water move"),
                timestamp_writes: None,
            });
            let [cells, flux] = &self.rebase_groups[self.current];
            self.dispatch(&mut pass, &self.pipelines.rebase_cells, cells, SLOT_REBASE);
            self.dispatch(&mut pass, &self.pipelines.rebase_flux, flux, SLOT_REBASE);
            if let Some(sediment) = &self.sediment {
                sediment.dispatch(&mut pass, self.config.size, self.current, false);
            }
        }
        self.device.queue.submit([encoder.finish()]);
        self.current = 1 - self.current;
        true
    }

    /// Waits for the GPU and copies the water back. For tests and tools: it stalls the frame.
    ///
    /// # Errors
    /// [`RenderError`] when the wait or the mapping fails.
    pub fn readback(&mut self) -> Result<ShallowReadback, RenderError> {
        let bytes = self.cells[0].size();
        let staging = self.device.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("shallow water readback"),
            size: 2 * bytes + COUNTER_BYTES,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut encoder = self.encoder("shallow water readback");
        encoder.copy_buffer_to_buffer(&self.cells[self.current], 0, &staging, 0, bytes);
        encoder.copy_buffer_to_buffer(&self.flux[self.current], 0, &staging, bytes, bytes);
        encoder.copy_buffer_to_buffer(&self.counters, 0, &staging, 2 * bytes, COUNTER_BYTES);
        self.device.queue.submit([encoder.finish()]);
        let data = map_and_read(&self.device.device, &staging)?;
        // The wait finished every earlier readback too; take that one first so the counters stay in order.
        self.collect_counters();
        let (state, counters) = data.split_at(2 * bytes as usize);
        let (cells, flux) = state.split_at(bytes as usize);
        let counters: Counters = bytemuck::pod_read_unaligned(counters);
        let measured = self.stats.max_depth;
        self.absorb(counters);
        if self.stats.dt == 0.0 {
            // No substep has measured a depth yet.
            self.stats.max_depth = measured;
        }
        let cells: Vec<[f32; 4]> = bytemuck::pod_collect_to_vec(cells);
        Ok(ShallowReadback {
            budget: self.budget(&cells, &counters),
            cells,
            flux: bytemuck::pod_collect_to_vec(flux),
        })
    }

    /// Median GPU time of a frame of `substeps` substeps over `bed`, after a warm-up.
    ///
    /// # Errors
    /// [`ShallowWaterError`] when the solver cannot be made or the timestamps cannot be read.
    pub fn measure_cost(
        device: &RenderDevice,
        config: ShallowWaterConfig,
        bed: &dyn SwashBedSource,
        substeps: u32,
        frames: u32,
    ) -> Result<ShallowWaterCost, ShallowWaterError> {
        const WARM_UP: u32 = 30;
        let (substeps, frames) = (substeps.max(1), frames.max(1));
        let mut solver = Self::new(device, config, [0.0, 0.0], bed)?;
        let gpu = &device.device;
        let dt = MAX_COST_FRAME / substeps as f32;
        let timed = gpu.features().contains(wgpu::Features::TIMESTAMP_QUERY);
        let mut samples = Vec::with_capacity(frames as usize);
        if timed {
            let queries = gpu.create_query_set(&wgpu::QuerySetDescriptor {
                label: Some("shallow water cost"),
                ty: wgpu::QueryType::Timestamp,
                count: 2,
            });
            let buffer = |usage| {
                gpu.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("shallow water cost"),
                    size: 16,
                    usage,
                    mapped_at_creation: false,
                })
            };
            let resolve = buffer(wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC);
            let staging = buffer(wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST);
            let period = f64::from(device.queue.get_timestamp_period());
            for frame in 0..WARM_UP + frames {
                let mut encoder = solver.encoder("shallow water cost");
                let stamps = wgpu::ComputePassTimestampWrites {
                    query_set: &queries,
                    beginning_of_pass_write_index: Some(0),
                    end_of_pass_write_index: Some(1),
                };
                solver.encode_steps(&mut encoder, dt, substeps, Some(MAX_COST_FRAME), Some(stamps));
                encoder.resolve_query_set(&queries, 0..2, &resolve, 0);
                encoder.copy_buffer_to_buffer(&resolve, 0, &staging, 0, 16);
                device.queue.submit([encoder.finish()]);
                let data = map_and_read(gpu, &staging)?;
                let ticks: [u64; 2] = bytemuck::pod_read_unaligned(&data);
                if frame >= WARM_UP {
                    samples.push(ticks[1].saturating_sub(ticks[0]) as f64 * period * 1.0e-6);
                }
            }
        }
        samples.sort_by(f64::total_cmp);
        Ok(ShallowWaterCost {
            size: solver.config.size,
            substeps,
            frames,
            compute_ms: samples.get(samples.len() / 2).copied(),
            gpu_bytes: solver.gpu_bytes(),
        })
    }
}

/// Frame length that [`ShallowWaterGpu::measure_cost`] simulates (s).
const MAX_COST_FRAME: f32 = 1.0 / 60.0;

/// Waits for the GPU, copies a mapped buffer out and unmaps it.
pub(super) fn map_and_read(device: &wgpu::Device, buffer: &wgpu::Buffer) -> Result<Vec<u8>, RenderError> {
    let (sender, receiver) = std::sync::mpsc::channel();
    buffer.slice(..).map_async(wgpu::MapMode::Read, move |result| {
        // The receiver outlives the wait below, so this only fails when the caller already gave up.
        let _ = sender.send(result);
    });
    device
        .poll(wgpu::PollType::wait_indefinitely())
        .map_err(RenderError::Poll)?;
    receiver
        .recv()
        .map_err(|_| RenderError::Readback("the map callback was dropped".into()))?
        .map_err(|error| RenderError::Readback(error.to_string()))?;
    let data = buffer
        .slice(..)
        .get_mapped_range()
        .map_err(|error| RenderError::Readback(error.to_string()))?
        .to_vec();
    buffer.unmap();
    Ok(data)
}

/// Rust and WGSL struct pairs of the solver.
pub(crate) fn contract_rows() -> Vec<regia_render::ContractRow> {
    vec![
        regia_render::contract_row!(
            "shallow_water.wgsl",
            "ShallowParams",
            Params {
                grid,
                flags,
                timing,
                limits,
                physics,
                border_kind,
                border_level,
                sources
            }
        ),
        regia_render::contract_row!(
            "shallow_water.wgsl",
            "ShallowCounters",
            Counters {
                max_depth,
                limited_faces,
                ledger
            }
        ),
        regia_render::contract_row!(
            "shallow_water.wgsl",
            "ShallowCoupling",
            CouplingParams {
                modes,
                sea_sides,
                still,
                disc,
                refresh,
                weights,
                samples,
                discs
            }
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shallow_shader_parses_and_passes_dx12_checks() {
        naga::front::wgsl::parse_str(SHADER).expect("shader parses");
        let layout =
            regia_render::wgsl_function_layout_errors(SHADER_NAME, SHADER).expect("layout check runs");
        assert!(layout.is_empty(), "{layout:?}");
        let dx12 = regia_render::shader_hlsl::wgsl_dx12_problems(&[(SHADER_NAME, SHADER)]);
        assert!(dx12.is_empty(), "{dx12:?}");
    }
}
