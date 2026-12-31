// SPDX-License-Identifier: MPL-2.0
//! The GPU side of the denoiser's debug grid (`shaders/gi_denoise_grid.wgsl`).
//!
//! The denoiser's buffers are reused from pass to pass, so a stage has to be copied while the
//! denoiser runs: [`GridTiles`] records one small dispatch after each stage into a buffer the size
//! of the frame. It exists only once a caller asked for the grid.

use super::GiDenoiseSettings;
use super::confidence::confidence_cells;
use super::grid::{GiDenoiseGrid, GridPixel, GridTile, TileKind, grid_layout_with};
use crate::device::{TrackedDevice, TrackedQueue};
use crate::frame_work::counted::*;

const SOURCE: &str = include_str!("../../shaders/gi_denoise_grid.wgsl");
const WORKGROUP: u32 = 8;
const VEC4: u64 = 16;
/// Tiles before the à-trous passes: raw, demodulated, history, variance.
const FIXED_TILES: u32 = 4;
/// Uniform slots: the fixed tiles, one per à-trous pass, the output and the confidence.
const TILE_SLOTS: u64 = FIXED_TILES as u64 + super::MAX_ATROUS_ITERATIONS as u64 + 2;

/// `TileParams` in the shader.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
struct TileParams {
    rect: [u32; 4],
    frame: [u32; 4],
    kind: [u32; 4],
    scale: [f32; 4],
}

/// The denoiser whose stages the tiles show: its buffers and what it does this frame.
#[derive(Clone, Copy)]
pub(crate) struct GridSources<'a> {
    pub(crate) input: &'a wgpu::Buffer,
    pub(crate) acc: &'a wgpu::Buffer,
    pub(crate) ping: &'a wgpu::Buffer,
    pub(crate) pong: &'a wgpu::Buffer,
    /// Changes whenever the buffers are recreated.
    pub(crate) generation: u64,
    /// Frame size, pixels.
    pub(crate) size: (u32, u32),
    pub(crate) settings: &'a GiDenoiseSettings,
    /// Whether the input is divided by a reflectance.
    pub(crate) demodulated: bool,
    /// The history-confidence cells, while that switch is on: the grid then has the confidence
    /// tile.
    pub(crate) cells: Option<GridCells<'a>>,
}

/// The denoiser's history-confidence cell buffer.
#[derive(Clone, Copy)]
pub(crate) struct GridCells<'a> {
    pub(crate) buffer: &'a wgpu::Buffer,
    /// Whether the buffer holds this frame's confidence. A frame that retraced nothing shows full
    /// confidence, whatever an earlier frame left in the buffer.
    pub(crate) live: bool,
}

/// The point of the denoiser's pass sequence a copy is recorded at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GridStage {
    /// After the temporal pass: the raw and the divided input, and the history length.
    Temporal,
    /// After the variance pass, which writes ping.
    Variance,
    /// After à-trous pass `k` (from 0): pong on even passes, ping on odd ones.
    Pass(u32),
    /// After the last pass (and the multiplication by the reflectance, when there is one).
    Output,
}

/// Which source group a tile reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Source {
    Input = 0,
    Acc = 1,
    Ping = 2,
    Pong = 3,
    Cells = 4,
}

/// The index of the confidence tile, after the output's, in a grid of `iterations` à-trous passes.
fn confidence_tile(iterations: u32) -> u32 {
    FIXED_TILES + iterations + 1
}

/// The buffer the variance pass (0 passes) or à-trous pass `passes - 1` wrote.
fn written_after(passes: u32) -> Source {
    if passes.is_multiple_of(2) {
        Source::Ping
    } else {
        Source::Pong
    }
}

struct GridFrame {
    size: (u32, u32),
    iterations: u32,
    generation: u64,
    grid_size: (u32, u32),
    tiles: Vec<GridTile>,
    grid: wgpu::Buffer,
    groups: [wgpu::BindGroup; 4],
    /// The group that reads the confidence cells, when the grid has their tile.
    cells_group: Option<wgpu::BindGroup>,
}

/// Copies the stages of one denoiser into its grid buffer.
pub(crate) struct GridTiles {
    layout: wgpu::BindGroupLayout,
    pipeline: wgpu::ComputePipeline,
    params: wgpu::Buffer,
    stride: u64,
    bytes: Vec<u8>,
    frame: Option<GridFrame>,
}

fn buffer_entry(
    binding: u32,
    visibility: wgpu::ShaderStages,
    ty: wgpu::BufferBindingType,
    dynamic: Option<u64>,
) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility,
        ty: wgpu::BindingType::Buffer {
            ty,
            has_dynamic_offset: dynamic.is_some(),
            min_binding_size: dynamic.and_then(wgpu::BufferSize::new),
        },
        count: None,
    }
}

impl GridTiles {
    pub(crate) fn new(device: &TrackedDevice) -> Self {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("gi denoise grid"),
            source: crate::wgsl_source(SOURCE),
        });
        let params_size = size_of::<TileParams>() as u64;
        let storage = |read_only| wgpu::BufferBindingType::Storage { read_only };
        let compute = wgpu::ShaderStages::COMPUTE;
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("gi denoise grid bgl"),
            entries: &[
                buffer_entry(0, compute, wgpu::BufferBindingType::Uniform, Some(params_size)),
                buffer_entry(1, compute, storage(true), None),
                buffer_entry(2, compute, storage(false), None),
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("gi denoise grid"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("gi denoise grid tile"),
            layout: Some(&pipeline_layout),
            module: &module,
            entry_point: Some("tile"),
            compilation_options: Default::default(),
            cache: crate::pipeline_cache::cache_for(device).as_deref(),
        });
        let align = u64::from(device.limits().min_uniform_buffer_offset_alignment).max(1);
        let stride = params_size.div_ceil(align) * align;
        let params = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("gi denoise grid params"),
            size: stride * TILE_SLOTS,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Self {
            layout,
            pipeline,
            params,
            stride,
            bytes: vec![0; (stride * TILE_SLOTS) as usize],
            frame: None,
        }
    }

    /// Sizes the grid to the frame and uploads the tile parameters where they changed.
    pub(crate) fn prepare(&mut self, device: &TrackedDevice, queue: &TrackedQueue, sources: GridSources<'_>) {
        let GridSources {
            generation,
            size,
            settings,
            demodulated,
            cells,
            ..
        } = sources;
        let iterations = settings.atrous_iterations;
        let current = self.frame.as_ref().is_some_and(|f| {
            (f.size, f.iterations, f.generation, f.cells_group.is_some())
                == (size, iterations, generation, cells.is_some())
        });
        if !current {
            self.frame = Some(self.build_frame(device, sources));
        }
        let Some(frame) = self.frame.as_ref() else {
            return;
        };
        let mut bytes = vec![0u8; self.bytes.len()];
        // The cell side, the columns of cells and the first slot of the section the last filter
        // pass wrote (`confidence_at` in `gi_denoise.wgsl`).
        let (cols, rows) = confidence_cells(size.0, size.1, settings.confidence_divisor);
        let section = 1 + settings.confidence_passes % 2;
        let cell_words = [settings.confidence_divisor, cols, section * cols * rows];
        let sensitivity = match cells {
            Some(GridCells { live: true, .. }) => settings.confidence_sensitivity,
            _ => 0.0,
        };
        for (index, tile) in (0u32..).zip(&frame.tiles) {
            let (kind, slots) = match index {
                0 => (TileKind::Raw, super::gpu::INPUT_SLOTS),
                1 if demodulated => (TileKind::Demodulated, super::gpu::INPUT_SLOTS),
                1 => (TileKind::Raw, super::gpu::INPUT_SLOTS),
                2 => (TileKind::History, super::gpu::ACC_SLOTS),
                3 => (TileKind::Variance, 1),
                // 0 slots per pixel: the tile indexes the cells itself.
                k if k == confidence_tile(iterations) => (TileKind::Confidence, 0),
                _ => (TileKind::Light, 1),
            };
            let cell_words = if kind == TileKind::Confidence {
                cell_words
            } else {
                [0; 3]
            };
            let params = TileParams {
                rect: [tile.x, tile.y, tile.width, tile.height],
                frame: [size.0, size.1, frame.grid_size.0, slots as u32],
                kind: [kind as u32, cell_words[0], cell_words[1], cell_words[2]],
                scale: [settings.max_history, sensitivity, 0.0, 0.0],
            };
            let start = (u64::from(index) * self.stride) as usize;
            bytes[start..start + size_of::<TileParams>()].copy_from_slice(bytemuck::bytes_of(&params));
        }
        if bytes != self.bytes {
            queue.write_buffer(&self.params, 0, &bytes);
            self.bytes = bytes;
        }
    }

    fn build_frame(&self, device: &TrackedDevice, sources: GridSources<'_>) -> GridFrame {
        let (size, iterations) = (sources.size, sources.settings.atrous_iterations);
        let (grid_size, tiles) = grid_layout_with(size.0, size.1, iterations, sources.cells.is_some());
        let grid = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("gi denoise grid"),
            size: u64::from(grid_size.0) * u64::from(grid_size.1) * VEC4,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let group = |source: &wgpu::Buffer| {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("gi denoise grid"),
                layout: &self.layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                            buffer: &self.params,
                            offset: 0,
                            size: wgpu::BufferSize::new(size_of::<TileParams>() as u64),
                        }),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: source.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: grid.as_entire_binding(),
                    },
                ],
            })
        };
        let groups = [sources.input, sources.acc, sources.ping, sources.pong].map(group);
        let cells_group = sources.cells.map(|cells| group(cells.buffer));
        GridFrame {
            size,
            iterations,
            generation: sources.generation,
            grid_size,
            tiles,
            grid,
            groups,
            cells_group,
        }
    }

    /// Records the copies of `stage`. Sets the pass's pipeline and bind group 0: the caller sets
    /// its own again.
    pub(crate) fn record(&self, pass: &mut wgpu::ComputePass<'_>, stage: GridStage) {
        let Some(frame) = self.frame.as_ref() else {
            return;
        };
        pass.counted_set_pipeline(&self.pipeline);
        let mut copy = |index: u32, source: Source| {
            let Some(tile) = frame.tiles.get(index as usize) else {
                return;
            };
            let group = match source {
                Source::Cells => frame.cells_group.as_ref(),
                _ => frame.groups.get(source as usize),
            };
            let Some(group) = group else {
                return;
            };
            let offset = (u64::from(index) * self.stride) as u32;
            pass.counted_set_bind_group(0, group, &[offset]);
            pass.counted_dispatch(tile.width.div_ceil(WORKGROUP), tile.height.div_ceil(WORKGROUP), 1);
        };
        match stage {
            GridStage::Temporal => {
                copy(0, Source::Input);
                copy(1, Source::Input);
                copy(2, Source::Acc);
                // The temporal pass has read the cells: they are this frame's confidence.
                copy(confidence_tile(frame.iterations), Source::Cells);
            }
            GridStage::Variance => copy(3, written_after(0)),
            GridStage::Pass(k) => copy(FIXED_TILES + k, written_after(k + 1)),
            GridStage::Output => copy(FIXED_TILES + frame.iterations, written_after(frame.iterations)),
        }
    }

    /// The grid buffer and its size in pixels, once prepared.
    pub(crate) fn grid(&self) -> Option<(&wgpu::Buffer, (u32, u32))> {
        self.frame.as_ref().map(|f| (&f.grid, f.grid_size))
    }

    /// The grid image from the buffer's read-back floats.
    pub(crate) fn image(&self, floats: &[f32]) -> GiDenoiseGrid {
        let Some(frame) = self.frame.as_ref() else {
            return GiDenoiseGrid::default();
        };
        GiDenoiseGrid {
            width: frame.grid_size.0,
            height: frame.grid_size.1,
            tiles: frame.tiles.clone(),
            pixels: floats
                .as_chunks::<4>()
                .0
                .iter()
                .map(|v| GridPixel {
                    rgb: [v[0], v[1], v[2]],
                    light: v[3] > 0.0,
                })
                .collect(),
        }
    }
}

/// Rust and WGSL struct rows of this module (`shader_contract`, ADR-3002).
pub(crate) fn contract_rows() -> Vec<crate::ContractRow> {
    vec![crate::contract_row!(
        "gi_denoise_grid.wgsl",
        "TileParams",
        TileParams {
            rect,
            frame,
            kind,
            scale
        }
    )]
}

#[cfg(test)]
mod tests {
    use super::super::grid::GRID_COLUMNS;
    use super::*;

    #[test]
    fn the_shader_parses_validates_and_knows_every_kind() {
        let module = naga::front::wgsl::parse_str(SOURCE).expect("gi_denoise_grid.wgsl parses");
        let _info = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::all(),
        )
        .validate(&module)
        .expect("gi_denoise_grid.wgsl validates");
        for (name, kind) in [
            ("KIND_LIGHT", TileKind::Light),
            ("KIND_DEMODULATED", TileKind::Demodulated),
            ("KIND_HISTORY", TileKind::History),
            ("KIND_VARIANCE", TileKind::Variance),
            ("KIND_RAW", TileKind::Raw),
            ("KIND_CONFIDENCE", TileKind::Confidence),
        ] {
            let line = format!("const {name}: u32 = {}u;", kind as u32);
            assert!(SOURCE.contains(&line), "{line}");
        }
    }

    #[test]
    fn every_stage_has_a_uniform_slot() {
        let iterations = super::super::MAX_ATROUS_ITERATIONS;
        let (_, tiles) = grid_layout_with(1920, 1080, iterations, true);
        assert_eq!(tiles.len() as u64, TILE_SLOTS);
        assert_eq!(tiles[confidence_tile(iterations) as usize].label, "confidence");
        assert_eq!(GRID_COLUMNS, FIXED_TILES);
    }
}
