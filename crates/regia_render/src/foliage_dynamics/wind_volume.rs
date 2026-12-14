// SPDX-License-Identifier: MPL-2.0
//! Foliage dynamics on the GPU (spec 141): the camera wind volumes (§ 5.2, ADR-11450).
//!
//! [`crate::foliage_dynamics::WindFieldGpu`] keeps two levels of the wind field on the device,
//! each filled by one compute pass (`shaders/wind_field.wgsl`) from the per-tick constants of the CPU mirror
//! ([`regia_scene::wind_field::WindFrame::pack`]), so a cell equals
//! [`regia_scene::wind_field::WindField::sample`] at its grid point to rounding:
//!
//! - the **near volume**, camera-centered, re-centered in whole cells, refreshed every simulation
//!   tick (or every second tick on the tiers that ask for it);
//! - the **coarse level**, 16 m cells over 2 km, refreshed at about 4 Hz.
//!
//! Each level keeps **two time slices** (the current refresh and the one before), each with its
//! own origin cell and tick, so a consumer can interpolate in time and compute motion vectors.
//! Cells are stored toroidally: grid point `world_cell` lives in slot `world_cell mod dims`, so a
//! re-center moves no data and a cell keeps its slot in both slices.
//!
//! A cell is `vec4<f32>(velocity.xyz m/s, turbulence σ m/s)` in a storage buffer: spec 141 § 16
//! allows a storage buffer for the volume, and the `1e-4` relative bar against the mirror is
//! below half precision (ADR-11450). The consumers (the modal pass, grass) are later briefs; this
//! module owns the volumes and their passes and is driven by whoever owns the frame's foliage
//! passes (call [`crate::foliage_dynamics::WindFieldGpu::update`] once per simulation tick
//! before they run).

use regia_scene::wind_field::{WIND_PACK_WORDS, WindField};
use wgpu::util::DeviceExt;

use crate::{RenderDevice, RenderError};

/// Invocations per workgroup (`@workgroup_size` in `wind_field.wgsl`).
const WORKGROUP: u32 = 64;
/// Bytes of one cell.
const CELL_BYTES: u64 = 16;
/// Words of a level's grid block.
const GRID_WORDS: usize = 12;

/// The size and refresh rate of one wind volume level (spec 141 § 15.1).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WindVolumeConfig {
    /// Cells along X, Y and Z.
    pub dims: [u32; 3],
    /// Cell size, meters.
    pub cell_m: f32,
    /// Simulation ticks between refreshes (1 every tick, 2 every second tick).
    pub refresh_ticks: u32,
}

impl WindVolumeConfig {
    /// Desktop High: 128 × 32 × 128 cells of 2 m, every tick.
    pub const DESKTOP_HIGH: Self = Self {
        dims: [128, 32, 128],
        cell_m: 2.0,
        refresh_ticks: 1,
    };
    /// Desktop Low and macOS: 64 × 16 × 64 cells of 4 m, every tick.
    pub const DESKTOP_LOW: Self = Self {
        dims: [64, 16, 64],
        cell_m: 4.0,
        refresh_ticks: 1,
    };
    /// Steam Deck: 64 × 16 × 64 cells of 4 m, every second tick.
    pub const DECK: Self = Self {
        dims: [64, 16, 64],
        cell_m: 4.0,
        refresh_ticks: 2,
    };
    /// iOS and Android: 32 × 8 × 32 cells of 4 m, every second tick.
    pub const MOBILE: Self = Self {
        dims: [32, 8, 32],
        cell_m: 4.0,
        refresh_ticks: 2,
    };
    /// The coarse level: 128 × 8 × 128 cells of 16 m (2 km square, 128 m tall), every 15 ticks
    /// (4 Hz at 60 Hz).
    pub const COARSE: Self = Self {
        dims: [128, 8, 128],
        cell_m: 16.0,
        refresh_ticks: 15,
    };

    /// The number of cells.
    #[must_use]
    pub fn cells(&self) -> u32 {
        self.dims[0] * self.dims[1] * self.dims[2]
    }

    /// The origin cell (lowest corner) of a volume centered on `center`, snapped to whole cells.
    #[must_use]
    pub fn origin_cell(&self, center: [f32; 3]) -> [i32; 3] {
        let cell = |v: f32, n: u32| {
            let c = if v.is_finite() {
                (v / self.cell_m).floor()
            } else {
                0.0
            };
            c.clamp(-1.0e9, 1.0e9) as i32 - (n / 2) as i32
        };
        [
            cell(center[0], self.dims[0]),
            cell(center[1], self.dims[1]),
            cell(center[2], self.dims[2]),
        ]
    }

    /// The world position of grid point `local` of a volume whose origin cell is `origin`:
    /// `(origin + local) × cell`, in the order the shader computes it.
    #[must_use]
    pub fn point(&self, origin: [i32; 3], local: [u32; 3]) -> [f32; 3] {
        [
            (origin[0] + local[0] as i32) as f32 * self.cell_m,
            (origin[1] + local[1] as i32) as f32 * self.cell_m,
            (origin[2] + local[2] as i32) as f32 * self.cell_m,
        ]
    }

    /// The storage slot of world cell `world` (toroidal).
    #[must_use]
    pub fn slot(&self, world: [i32; 3]) -> usize {
        let wrap = |v: i32, n: u32| v.rem_euclid(n as i32) as usize;
        let (nx, ny) = (self.dims[0] as usize, self.dims[1] as usize);
        wrap(world[0], self.dims[0]) + nx * (wrap(world[1], self.dims[1]) + ny * wrap(world[2], self.dims[2]))
    }

    fn valid(&self) -> bool {
        self.dims.iter().all(|d| *d > 0)
            && u64::from(self.dims[0]) * u64::from(self.dims[1]) * u64::from(self.dims[2])
                <= u64::from(u32::MAX / 2)
            && self.cell_m.is_finite()
            && self.cell_m > 0.0
    }
}

/// Which level of the wind volume.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WindLevel {
    /// The camera-centered near volume.
    Near,
    /// The coarse level.
    Coarse,
}

/// One time slice of a level: what its buffer holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindSlice {
    /// The origin cell the slice was filled for.
    pub origin: [i32; 3],
    /// The simulation tick it was filled for.
    pub tick: u64,
}

struct Level {
    config: WindVolumeConfig,
    buffers: [wgpu::Buffer; 2],
    params: [wgpu::Buffer; 2],
    grids: [wgpu::Buffer; 2],
    slices: [Option<WindSlice>; 2],
    /// The slice the last refresh wrote.
    current: usize,
    bind_groups: Option<[wgpu::BindGroup; 2]>,
}

impl Level {
    fn new(device: &wgpu::Device, config: WindVolumeConfig, label: &str) -> Self {
        let size = u64::from(config.cells()) * CELL_BYTES;
        let buffer = |i: usize| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(&format!("wind volume {label} {i}")),
                size,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: false,
            })
        };
        let params = |i: usize| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(&format!("wind volume {label} params {i}")),
                size: (WIND_PACK_WORDS * 4) as u64,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        };
        let grid = |i: usize| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(&format!("wind volume {label} grid {i}")),
                size: (GRID_WORDS * 4) as u64,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        };
        Self {
            config,
            buffers: [buffer(0), buffer(1)],
            params: [params(0), params(1)],
            grids: [grid(0), grid(1)],
            slices: [None, None],
            current: 1,
            bind_groups: None,
        }
    }

    fn due(&self, tick: u64) -> bool {
        match self.slices[self.current] {
            None => true,
            Some(last) => tick < last.tick || tick - last.tick >= u64::from(self.config.refresh_ticks.max(1)),
        }
    }
}

/// What one [`crate::foliage_dynamics::WindFieldGpu::update`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WindUpdateReport {
    /// The near volume was refilled.
    pub near: bool,
    /// The coarse level was refilled.
    pub coarse: bool,
    /// Workgroups dispatched.
    pub workgroups: u32,
}

/// The wind field's GPU volumes and their compute pass (spec 141 § 5.2).
pub struct WindFieldGpu {
    pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
    roughness: wgpu::Buffer,
    roughness_words: Vec<f32>,
    near: Level,
    coarse: Level,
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

impl WindFieldGpu {
    /// Creates both levels and the pass. Needs compute (a backend without it runs the analytic
    /// tier only, spec 141 § 16).
    pub fn new(
        device: &RenderDevice,
        near: WindVolumeConfig,
        coarse: WindVolumeConfig,
    ) -> Result<Self, RenderError> {
        if !near.valid() || !coarse.valid() {
            return Err(RenderError::Shader(format!(
                "wind volume: invalid level size (near {near:?}, coarse {coarse:?})"
            )));
        }
        let max = device.device.limits().max_storage_buffer_binding_size;
        for level in [near, coarse] {
            let size = u64::from(level.cells()) * CELL_BYTES;
            if size > max {
                return Err(RenderError::UploadTooLarge(format!(
                    "wind volume of {} cells needs {size} bytes, the device binds {max}",
                    level.cells()
                )));
            }
        }
        let d = &device.device;
        let module = crate::lens::shader_module(
            &device.tracked(),
            "wind volume",
            include_str!("../../shaders/wind_field.wgsl"),
            "wind_field.wgsl",
            &[],
        )?;
        let layout = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("wind volume bgl"),
            entries: &[
                storage_entry(0, true),
                storage_entry(1, true),
                storage_entry(2, true),
                storage_entry(3, false),
            ],
        });
        let pipeline_layout = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("wind volume"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = d.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("wind volume"),
            layout: Some(&pipeline_layout),
            module: &module,
            entry_point: Some("cs_wind_volume"),
            compilation_options: Default::default(),
            cache: crate::pipeline_cache::cache_for(d).as_deref(),
        });
        let roughness = Self::roughness_buffer(d, 1);
        Ok(Self {
            pipeline,
            layout,
            roughness,
            roughness_words: Vec::new(),
            near: Level::new(d, near, "near"),
            coarse: Level::new(d, coarse, "coarse"),
        })
    }

    fn roughness_buffer(d: &wgpu::Device, words: usize) -> wgpu::Buffer {
        d.create_buffer(&wgpu::BufferDescriptor {
            label: Some("wind volume roughness"),
            size: (words.max(1) * 4) as u64,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        })
    }

    fn level(&self, level: WindLevel) -> &Level {
        match level {
            WindLevel::Near => &self.near,
            WindLevel::Coarse => &self.coarse,
        }
    }

    /// A level's size and refresh rate.
    #[must_use]
    pub fn config(&self, level: WindLevel) -> WindVolumeConfig {
        self.level(level).config
    }

    /// A level's buffers: `[current, previous]` with what each holds (`None` before its first
    /// refresh). Cells are `vec4<f32>` in toroidal slots ([`WindVolumeConfig::slot`]).
    #[must_use]
    pub fn slices(&self, level: WindLevel) -> [(&wgpu::Buffer, Option<WindSlice>); 2] {
        let l = self.level(level);
        let (cur, prev) = (l.current, 1 - l.current);
        [
            (&l.buffers[cur], l.slices[cur]),
            (&l.buffers[prev], l.slices[prev]),
        ]
    }

    /// Records the refresh of each level that is due at `tick` into `encoder`: the near volume
    /// centered on `camera`, the coarse level too. Each time slice keeps its own parameter and
    /// grid block updated on `encoder` (`copy_buffer_to_buffer`), so multiple due ticks may be
    /// recorded into one command encoder before a single submit without earlier slices observing
    /// later ticks' parameters.
    pub fn update(
        &mut self,
        device: &RenderDevice,
        encoder: &mut wgpu::CommandEncoder,
        field: &WindField,
        camera: [f32; 3],
        tick: u64,
    ) -> WindUpdateReport {
        let _span = tracing::debug_span!("wind_volume_update").entered();
        let mut report = WindUpdateReport::default();
        let (near_due, coarse_due) = (self.near.due(tick), self.coarse.due(tick));
        if !near_due && !coarse_due {
            return report;
        }
        let d = &device.device;
        let frame = field.frame(tick);
        let words = frame.pack();
        let params_bytes = word_bytes(&words);
        let params_staging = d.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("wind volume params staging"),
            contents: &params_bytes,
            usage: wgpu::BufferUsages::COPY_SRC,
        });
        // The maps: roughness, shelter table, canopy (ADR-11116), one storage buffer.
        let upload: Vec<f32> = field.pack_maps();
        if upload != self.roughness_words {
            if upload.len().max(1) * 4 > self.roughness.size() as usize {
                self.roughness = Self::roughness_buffer(d, upload.len());
                self.near.bind_groups = None;
                self.coarse.bind_groups = None;
            }
            if !upload.is_empty() {
                let bytes: Vec<u8> = upload.iter().flat_map(|v| v.to_le_bytes()).collect();
                let rough_staging = d.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some("wind volume roughness staging"),
                    contents: &bytes,
                    usage: wgpu::BufferUsages::COPY_SRC,
                });
                encoder.copy_buffer_to_buffer(&rough_staging, 0, &self.roughness, 0, bytes.len() as u64);
            }
            self.roughness_words = upload;
        }
        for (which, due) in [(WindLevel::Near, near_due), (WindLevel::Coarse, coarse_due)] {
            if !due {
                continue;
            }
            let groups = self.refresh(device, encoder, &params_staging, which, camera, tick);
            report.workgroups += groups;
            match which {
                WindLevel::Near => report.near = true,
                WindLevel::Coarse => report.coarse = true,
            }
        }
        report
    }

    fn refresh(
        &mut self,
        device: &RenderDevice,
        encoder: &mut wgpu::CommandEncoder,
        params_staging: &wgpu::Buffer,
        which: WindLevel,
        camera: [f32; 3],
        tick: u64,
    ) -> u32 {
        let d = &device.device;
        let (layout, roughness) = (&self.layout, &self.roughness);
        let level = match which {
            WindLevel::Near => &mut self.near,
            WindLevel::Coarse => &mut self.coarse,
        };
        let target = 1 - level.current;
        let config = level.config;
        let origin = config.origin_cell(camera);
        let mut grid = [0u32; GRID_WORDS];
        grid[0..3].copy_from_slice(&config.dims);
        grid[4] = origin[0] as u32;
        grid[5] = origin[1] as u32;
        grid[6] = origin[2] as u32;
        grid[8] = config.cell_m.to_bits();
        let grid_bytes = word_bytes(&grid);
        let grid_staging = d.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("wind volume grid staging"),
            contents: &grid_bytes,
            usage: wgpu::BufferUsages::COPY_SRC,
        });
        encoder.copy_buffer_to_buffer(
            params_staging,
            0,
            &level.params[target],
            0,
            (WIND_PACK_WORDS * 4) as u64,
        );
        encoder.copy_buffer_to_buffer(&grid_staging, 0, &level.grids[target], 0, (GRID_WORDS * 4) as u64);
        let groups = level.bind_groups.get_or_insert_with(|| {
            let group = |i: usize| {
                d.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("wind volume"),
                    layout,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: level.params[i].as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: roughness.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 2,
                            resource: level.grids[i].as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 3,
                            resource: level.buffers[i].as_entire_binding(),
                        },
                    ],
                })
            };
            [group(0), group(1)]
        });
        let workgroups = config.cells().div_ceil(WORKGROUP);
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some(match which {
                    WindLevel::Near => "wind volume near",
                    WindLevel::Coarse => "wind volume coarse",
                }),
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &groups[target], &[]);
            pass.dispatch_workgroups(workgroups, 1, 1);
        }
        level.slices[target] = Some(WindSlice { origin, tick });
        level.current = target;
        workgroups
    }

    /// Reads a level's current slice back (tests and debugging: one submit and a blocking
    /// wait). Cells are `[vx, vy, vz, σ]` in toroidal slot order.
    pub fn read_current(
        &self,
        device: &RenderDevice,
        level: WindLevel,
    ) -> Result<Vec<[f32; 4]>, RenderError> {
        let [(buffer, _), _] = self.slices(level);
        let d = &device.device;
        let size = buffer.size();
        let staging = d.create_buffer(&wgpu::BufferDescriptor {
            label: Some("wind volume readback"),
            size,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut encoder = d.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("wind volume readback"),
        });
        encoder.copy_buffer_to_buffer(buffer, 0, &staging, 0, size);
        device.queue.submit([encoder.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        staging.slice(..).map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        device
            .tracked()
            .poll(wgpu::PollType::wait_indefinitely())
            .map_err(RenderError::Poll)?;
        rx.recv()
            .map_err(|_| RenderError::Readback("map callback dropped".into()))?
            .map_err(|e| RenderError::Readback(e.to_string()))?;
        let bytes = staging
            .slice(..)
            .get_mapped_range()
            .map_err(|e| RenderError::Readback(e.to_string()))?
            .to_vec();
        staging.unmap();
        let (cells, _) = bytes.as_chunks::<16>();
        Ok(cells
            .iter()
            .map(|c| {
                let f = |i: usize| f32::from_le_bytes([c[i], c[i + 1], c[i + 2], c[i + 3]]);
                [f(0), f(4), f(8), f(12)]
            })
            .collect())
    }
}

/// `u32` words as little-endian bytes for a queue write.
fn word_bytes(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origins_snap_to_whole_cells_and_slots_wrap() {
        let c = WindVolumeConfig::MOBILE;
        assert_eq!(c.origin_cell([0.0, 0.0, 0.0]), [-16, -4, -16]);
        assert_eq!(c.origin_cell([3.9, 0.0, -0.1]), [-16, -4, -17]);
        assert_eq!(c.origin_cell([4.0, 0.0, 0.0]), [-15, -4, -16]);
        assert_eq!(c.origin_cell([f32::NAN, 0.0, 0.0])[0], -16);
        assert_eq!(c.point([-16, -4, -16], [0, 0, 0]), [-64.0, -16.0, -64.0]);
        // A world cell keeps its slot when the origin moves.
        assert_eq!(c.slot([5, 1, -3]), c.slot([5 + 32, 1 + 8, -3 - 32]));
        assert_eq!(c.slot([0, 0, 0]), 0);
        assert_eq!(c.slot([-1, 0, 0]), 31);
        let mut seen = vec![false; c.cells() as usize];
        let origin = c.origin_cell([123.0, 4.0, -77.0]);
        for z in 0..c.dims[2] as i32 {
            for y in 0..c.dims[1] as i32 {
                for x in 0..c.dims[0] as i32 {
                    let s = c.slot([origin[0] + x, origin[1] + y, origin[2] + z]);
                    assert!(!seen[s], "slot {s} used twice");
                    seen[s] = true;
                }
            }
        }
    }

    #[test]
    fn tier_sizes_follow_the_spec() {
        assert_eq!(WindVolumeConfig::DESKTOP_HIGH.cells(), 524_288);
        assert_eq!(WindVolumeConfig::DESKTOP_LOW.cells(), 65_536);
        assert_eq!(WindVolumeConfig::MOBILE.cells(), 8_192);
        assert_eq!(WindVolumeConfig::DECK.refresh_ticks, 2);
        assert_eq!(
            WindVolumeConfig::COARSE.dims[0] as f32 * WindVolumeConfig::COARSE.cell_m,
            2048.0
        );
        assert!(
            !WindVolumeConfig {
                dims: [0, 1, 1],
                cell_m: 1.0,
                refresh_ticks: 1
            }
            .valid()
        );
    }
}
