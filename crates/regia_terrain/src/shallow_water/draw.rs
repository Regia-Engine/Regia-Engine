// SPDX-License-Identifier: MPL-2.0
//! Draws the shallow-water window with the shading of the water bodies (spec 148 § 13).
//!
//! A compute pass turns the solver's cells into two maps, surface and detail. The mesh is made in the vertex
//! shader from the surface map: chunks of 16 × 16 cells whose quads double in size with distance. The fragment
//! shader is the water bodies' own: [`flowing_source`] puts it behind two entries, one for the window and one for
//! the bodies beside it, which give way to the window over the hand-over strip.

use std::ops::Range;

use bytemuck::{Pod, Zeroable};
use regia_core::glam::Vec3;
use serde::Serialize;

use super::{ShallowWaterGpu, ShallowWindow};
use crate::water_body::WaterClock;

const DRAW_SHADER: &str = include_str!("shallow_water_draw.wgsl");
const MAP_NAME: &str = "shallow_map.wgsl";
const MAP_SHADER: &str = include_str!("shallow_map.wgsl");
const MAP_WORKGROUP: u32 = 8;
const SURFACE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba32Float;
const DETAIL_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
/// Bytes of a cell in the two surface maps and the two detail maps.
const MAP_BYTES_PER_CELL: u64 = 2 * 16 + 2 * 8;
/// Format of the water's screen motion.
const MOTION_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;

/// Cells along a chunk's side.
const CHUNK_CELLS: u32 = 16;
/// Quads are one cell wide up to this distance from the eye (cells), then two, then four.
const FULL_DETAIL_CELLS: f32 = 120.0;
const HALF_DETAIL_CELLS: f32 = 240.0;
/// The water of a chunk lies within this height of the window's datum (m).
const CHUNK_HALF_HEIGHT: f32 = 1000.0;
/// A plane this far above the sea is another lake: the window does not replace it (m).
const SAME_WATER_RISE: f32 = 1.0;

/// Seconds after which 1/e of the foam is left.
const FOAM_SECONDS: f32 = 2.5;
/// Foam density that a break adds per second.
const FOAM_RATE: f32 = 1.6;
/// Longest time between two maps that the foam is carried over (s).
const MAX_MAP_SECONDS: f64 = 0.1;

const CHUNK_ATTRIBUTES: [wgpu::VertexAttribute; 1] = wgpu::vertex_attr_array![0 => Uint32x4];

/// `ShallowDraw` in the shader.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Pod, Zeroable)]
struct DrawUniform {
    grid: [f32; 4],
    view: [f32; 4],
    body: [f32; 4],
    slots: [u32; 4],
    before: [f32; 4],
    before_view_proj: [[f32; 4]; 4],
    silt_absorb: [f32; 4],
    silt_scatter: [f32; 4],
}

/// `ShallowMap` in the shader.
#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
struct MapUniform {
    grid: [i32; 4],
    step: [f32; 4],
    sediment: [f32; 4],
}

/// The window's water as the renderer needs it: made from the solver after each step and given to
/// [`crate::water_body::WaterRenderer::set_shallow`].
#[derive(Debug, Clone)]
pub struct ShallowDrawFeed {
    cells: wgpu::Buffer,
    sediment: Option<wgpu::Buffer>,
    turbidity: f32,
    window: ShallowWindow,
    strip_cells: u32,
    sea_level: Option<f32>,
}

impl ShallowDrawFeed {
    /// The current water of `solver`.
    #[must_use]
    pub fn new(solver: &ShallowWaterGpu) -> Self {
        Self {
            cells: solver.cells_buffer().clone(),
            sediment: solver.sediment_buffer().cloned(),
            turbidity: solver.config().sediment.turbidity,
            window: solver.window(),
            strip_cells: solver.config().coupling.strip_cells.max(1),
            sea_level: solver.sea_level(),
        }
    }

    /// Where the water lies.
    #[must_use]
    pub fn window(&self) -> ShallowWindow {
        self.window
    }

    /// Width of the strip over which the sea's picture turns into the window's (m).
    #[must_use]
    pub fn strip_width(&self) -> f32 {
        self.strip_cells as f32 * self.window.cell_size
    }

    /// World X and Z of the first cell's center.
    fn first_cell(&self) -> [f32; 2] {
        self.window.cell_center(0, 0)
    }
}

/// What the last drawn frame did for the window.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize)]
pub struct ShallowDrawStats {
    /// Cells inside the drawn chunks; 0 when the window is not drawn.
    pub drawn_cells: u32,
    /// Triangles of those chunks.
    pub triangles: u32,
    /// Pipelines made since the drawing was switched on.
    pub pipelines: u32,
    /// GPU memory of the maps and the chunk list (bytes).
    pub gpu_bytes: u64,
    /// GPU time of the maps and the draw at the last timing (ms); `None` before one.
    pub gpu_ms: Option<f32>,
    /// Pixels of the target that timing drew into.
    pub gpu_ms_pixels: u32,
}

/// The maps of the last frame, read back for tests and tools.
#[derive(Debug, Clone, PartialEq)]
pub struct ShallowMaps {
    /// Where the texels lie, in cells.
    pub window: ShallowWindow,
    /// Per cell: surface above the datum (m), signed depth (m), velocity along X and Z (m/s).
    pub surface: Vec<[f32; 4]>,
    /// Per cell: slope of the surface along X and Z, foam density, distance to the water beside dry ground
    /// (cells, 3 where none is that near), or the negative optical load in water (0 when clear).
    pub detail: Vec<[f32; 4]>,
}

/// A water body as the choice of the window's neighbor sees it.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct Neighbor {
    /// Slot in the body table.
    pub slot: u32,
    /// Still level (m).
    pub level: f32,
    /// Flow along X and Z (m/s).
    pub flow: [f32; 2],
    /// It has waves.
    pub sea: bool,
    /// The window replaces it: a flat body of water, not a river ribbon, a mesh or lava.
    pub flat: bool,
}

/// The body whose shading the window borrows, and the bit mask of the slots that give way to the window.
fn choose_neighbor(bodies: &[Neighbor], sea_level: Option<f32>) -> Option<(Neighbor, u32)> {
    let joins = |body: &&Neighbor| {
        body.flat && sea_level.is_none_or(|level| (body.level - level).abs() <= SAME_WATER_RISE)
    };
    let near = |body: &Neighbor| sea_level.map_or(0.0, |level| (body.level - level).abs());
    let best = bodies
        .iter()
        .filter(joins)
        .min_by(|a, b| b.sea.cmp(&a.sea).then(near(a).total_cmp(&near(b))))
        .or_else(|| bodies.iter().find(|body| body.flat))
        .or_else(|| bodies.first())?;
    let mask = bodies
        .iter()
        .filter(joins)
        .fold(0, |mask, body| mask | 1u32.checked_shl(body.slot).unwrap_or(0));
    Some((*best, mask))
}

/// The chunks to draw, sorted by quad size.
#[derive(Debug, Default)]
struct Chunks {
    /// Chunk along X and Z, cells per quad side, then two bits per edge (−X, +X, −Z, +Z) with the exponent of the
    /// neighbor's quad side.
    list: Vec<[u32; 4]>,
    /// Range of [`Self::list`] with quads of 1, 2 and 4 cells.
    runs: [Range<u32>; 3],
}

impl Chunks {
    /// Lists the chunks of `window` that `admits` (world box) lets through, for an eye at `eye`. `coarser` halves
    /// the distances.
    fn list(
        &mut self,
        window: &ShallowWindow,
        first: [f32; 2],
        eye: [f32; 3],
        coarser: bool,
        admits: impl Fn(Vec3, Vec3) -> bool,
    ) {
        self.list.clear();
        let count = window.size / CHUNK_CELLS;
        let cell = window.cell_size;
        let local = [(eye[0] - first[0]) / cell, (eye[2] - first[1]) / cell];
        let height = (eye[1] - window.datum) / cell;
        let scale = if coarser { 0.5 } else { 1.0 };
        let exponent = |x: u32, z: u32| {
            let gap = |chunk: u32, at: f32| {
                let low = (chunk * CHUNK_CELLS) as f32;
                (low - at).max(at - low - CHUNK_CELLS as f32).max(0.0)
            };
            let (dx, dz) = (gap(x, local[0]), gap(z, local[1]));
            let distance = (dx * dx + dz * dz + height * height).sqrt();
            if distance < FULL_DETAIL_CELLS * scale {
                0u32
            } else if distance < HALF_DETAIL_CELLS * scale {
                1
            } else {
                2
            }
        };
        for level in 0..3u32 {
            let start = self.list.len() as u32;
            for z in 0..count {
                for x in 0..count {
                    if exponent(x, z) != level {
                        continue;
                    }
                    let low = |chunk: u32, axis: usize| first[axis] + (chunk * CHUNK_CELLS) as f32 * cell;
                    let side = CHUNK_CELLS as f32 * cell;
                    let min = Vec3::new(low(x, 0), window.datum - CHUNK_HALF_HEIGHT, low(z, 1));
                    let max = min + Vec3::new(side, 2.0 * CHUNK_HALF_HEIGHT, side);
                    if !admits(min, max) {
                        continue;
                    }
                    let beside = |inside: bool, x: u32, z: u32| if inside { exponent(x, z) } else { level };
                    let edges = beside(x > 0, x.wrapping_sub(1), z)
                        | beside(x + 1 < count, x + 1, z) << 2
                        | beside(z > 0, x, z.wrapping_sub(1)) << 4
                        | beside(z + 1 < count, x, z + 1) << 6;
                    self.list.push([x, z, 1 << level, edges]);
                }
            }
            self.runs[level as usize] = start..self.list.len() as u32;
        }
    }

    /// Vertices of a chunk in run `level`.
    fn vertices(level: usize) -> u32 {
        let per = CHUNK_CELLS >> level;
        6 * per * per
    }

    fn triangles(&self) -> u32 {
        self.runs
            .iter()
            .enumerate()
            .map(|(level, run)| (run.end - run.start) * Self::vertices(level) / 3)
            .sum()
    }
}

/// Replaces `from`, which `source` must hold exactly once.
fn swap_once(source: &mut String, from: &str, to: &str) -> Result<(), String> {
    match source.matches(from).count() {
        1 => {
            *source = source.replacen(from, to, 1);
            Ok(())
        }
        found => Err(format!(
            "water_body.wgsl holds {found} of the text to replace: {from:?}"
        )),
    }
}

/// `water_body.wgsl` with the shallow-water window drawn beside the bodies: its two surface entries become
/// functions, the flowing water's slope and foam join the shading at the `@shallow-carry` mark, and
/// `shallow_water_draw.wgsl` follows with the new entries.
///
/// # Errors
/// The text that is missing from `water_body` or stands there more than once.
pub fn flowing_source(water_body: &str) -> Result<String, String> {
    let mut source = water_body.to_owned();
    let mut swap = |from: &str, to: &str| swap_once(&mut source, from, to);
    swap(
        "@fragment\nfn fs_main(in: VsOut, @builtin(front_facing) front_face: bool) -> @location(0) vec4<f32> {",
        "fn shade_water(in: VsOut, front_face: bool, carry: SurfaceCarry) -> vec4<f32> {",
    )?;
    swap(
        "@fragment\nfn fs_water_surface(in: VsOut, @builtin(front_facing) front_face: bool) -> @location(0) vec4<f32> {",
        "fn publish_water(in: VsOut, front_face: bool, suspended: f32, window: bool) -> vec4<f32> {",
    )?;
    // The window's surface is a height field with its own waterline, whatever body it borrows the look of.
    swap(
        "let mesh = body.glitter.y > 0.5; // @shallow-mesh",
        "let mesh = body.glitter.y > 0.5 && carry.on < 0.5;",
    )?;
    swap(
        "let mesh = body.glitter.y > 0.5; // @shallow-publish-mesh",
        "let mesh = body.glitter.y > 0.5 && !window;",
    )?;
    swap(
        "clip_shore(in); // @shallow-publish-shore",
        "if (!window) { clip_shore(in); }",
    )?;
    swap(
        "let depth = shore_depth(sfield, sb, bed.x, in, world_h);",
        "let depth = carried_shore_depth(carry, sfield, sb, bed.x, in, world_h);",
    )?;
    swap(
        "    // @shallow-carry\n",
        "    if (carry.on > 0.5) {\n        \
         wave_grad = wave_grad * carry.sea + carry.grad;\n        \
         foam = foam * carry.sea + carry.foam;\n        \
         ocean_lost = ocean_lost * carry.sea;\n    }\n",
    )?;
    swap(
        "let stretch = mix(1.0, 0.4, smoothstep(0.05, 0.8, length(local_flow)));",
        "let stretch = select(mix(1.0, 0.4, smoothstep(0.05, 0.8, length(local_flow))), 1.0, carry.on > 0.5);",
    )?;
    swap(
        "let swash_w = swash_strip_weight(s.xz);",
        "let swash_w = swash_strip_weight(s.xz) * swash_beside_shallow(s.xz);",
    )?;
    swap(
        "let swash_w_p = swash_strip_weight(p.xz);",
        "let swash_w_p = swash_strip_weight(p.xz) * swash_beside_shallow(p.xz);",
    )?;
    swap("let suspended = 0.0; // @shallow-publish", "")?;
    swap(
        "let suspended = 0.0; // @shallow-column",
        "let suspended = carry.suspended;",
    )?;
    swap(
        "let suspended = 0.0; // @shallow-fog",
        "let suspended = suspended_along(eye.xz, dir.xz * path, min(u32(frame.misc.w) - 2u, 15u));",
    )?;
    swap(
        "// @shallow-extinction",
        "if (suspended > 0.0) { return clear + (shallow.silt_absorb.rgb + shallow.silt_scatter.rgb) * suspended; }",
    )?;
    swap(
        "// @shallow-albedo",
        "if (suspended > 0.0) { return (vec3<f32>(body.absorption.w) + shallow.silt_scatter.rgb * suspended) / divisor; }",
    )?;
    source.push('\n');
    source.push_str(DRAW_SHADER);
    Ok(source)
}

/// The three bind groups of the water bodies' draw.
pub(crate) struct WaterGroups<'a> {
    pub frame: &'a wgpu::BindGroup,
    pub caustics: &'a wgpu::BindGroup,
    pub receive: &'a wgpu::BindGroup,
}

impl WaterGroups<'_> {
    fn bind(&self, pass: &mut wgpu::RenderPass<'_>) {
        pass.set_bind_group(0, self.frame, &[]);
        pass.set_bind_group(1, self.caustics, &[]);
        pass.set_bind_group(2, self.receive, &[]);
    }
}

/// What a view gives to [`ShallowDraw::prepare`].
pub(crate) struct ShallowView<'a> {
    pub view_proj: [[f32; 4]; 4],
    /// Eye in world space.
    pub eye: [f32; 3],
    /// Coarser mesh.
    pub low: bool,
    pub clock: WaterClock,
    /// 6 depth, 7 velocity, 8 owner; 0 off.
    pub debug: f32,
    pub bodies: &'a [Neighbor],
}

/// The pipelines of one target format.
#[derive(Clone)]
struct Pair {
    /// Every water body but the window.
    shared: wgpu::RenderPipeline,
    /// The window.
    flowing: wgpu::RenderPipeline,
    /// The wet ground beside the window's water; `None` for the surface that later layers read.
    bank: Option<wgpu::RenderPipeline>,
}

/// Two maps of each kind; the solver's frames alternate between them.
struct Maps {
    size: u32,
    surface: [wgpu::Texture; 2],
    detail: [wgpu::Texture; 2],
    chunks: wgpu::Buffer,
}

/// A map bind group with the solver buffer and the map it was made for.
type MapGroup = (wgpu::Buffer, Option<wgpu::Buffer>, usize, wgpu::BindGroup);

/// GPU state of the window's draw. It exists only while the window is drawn.
pub(crate) struct ShallowDraw {
    device: wgpu::Device,
    queue: wgpu::Queue,
    module: wgpu::ShaderModule,
    layout: wgpu::PipelineLayout,
    group_layout: wgpu::BindGroupLayout,
    map_layout: wgpu::BindGroupLayout,
    map_pipeline: wgpu::ComputePipeline,
    body_stride: u64,
    pairs: Vec<(wgpu::TextureFormat, Pair)>,
    fog: Vec<(wgpu::TextureFormat, wgpu::RenderPipeline)>,
    surface: Option<Pair>,
    motion: Option<wgpu::RenderPipeline>,
    uniform: wgpu::Buffer,
    map_uniform: wgpu::Buffer,
    maps: Option<Maps>,
    map_groups: Vec<MapGroup>,
    groups: [Option<wgpu::BindGroup>; 2],
    /// Map that holds the newest water.
    front: usize,
    feed: ShallowDrawFeed,
    /// The feed whose water is in the other map.
    last_window: Option<ShallowWindow>,
    last_tick: Option<u64>,
    /// The feed has not been turned into maps yet.
    pending: bool,
    map_seconds: f32,
    chunks: Chunks,
    ready: bool,
    drawn: Option<DrawUniform>,
    stats: ShallowDrawStats,
}

/// The water bodies' pipeline state that the draw builds on.
pub(crate) struct WaterLayouts<'a> {
    pub shader: &'a str,
    pub fragment_storage: bool,
    pub frame: &'a wgpu::BindGroupLayout,
    pub caustics: &'a wgpu::BindGroupLayout,
    pub receive: &'a wgpu::BindGroupLayout,
    /// Bytes of a vertex of the bodies' mesh.
    pub body_stride: u64,
}

fn texture_entry(binding: u32, visibility: wgpu::ShaderStages) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: false },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    }
}

fn buffer_entry(
    binding: u32,
    visibility: wgpu::ShaderStages,
    ty: wgpu::BufferBindingType,
) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility,
        ty: wgpu::BindingType::Buffer {
            ty,
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

fn storage_texture_entry(binding: u32, format: wgpu::TextureFormat) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::StorageTexture {
            access: wgpu::StorageTextureAccess::WriteOnly,
            format,
            view_dimension: wgpu::TextureViewDimension::D2,
        },
        count: None,
    }
}

fn view_of(texture: &wgpu::Texture) -> wgpu::TextureView {
    texture.create_view(&wgpu::TextureViewDescriptor::default())
}

/// Logs what `scope` caught; `true` when it caught nothing.
fn passed(scope: wgpu::ErrorScopeGuard, what: &str) -> bool {
    match regia_core::tasks::block_on(scope.pop()) {
        Some(error) => {
            tracing::error!(target: "regia_terrain", "{what}: {error}");
            false
        }
        None => true,
    }
}

impl ShallowDraw {
    /// Builds the draw for `feed`. `None` (with a logged error) when the device refuses the shader.
    pub fn new(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        water: &WaterLayouts<'_>,
        feed: ShallowDrawFeed,
    ) -> Option<Self> {
        let _span = tracing::info_span!("shallow_water_draw_build").entered();
        let source = match flowing_source(water.shader) {
            Ok(source) => source,
            Err(error) => {
                tracing::error!(target: "regia_terrain", "shallow water draw: {error}");
                return None;
            }
        };
        let source = crate::water_body::receive::shader_source(&source, water.fragment_storage);
        let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("shallow_water_draw.wgsl"),
            source: regia_render::wgsl_source(&source),
        });
        let both = wgpu::ShaderStages::VERTEX_FRAGMENT;
        let uniform_type = wgpu::BufferBindingType::Uniform;
        let group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("shallow water draw layout"),
            entries: &[
                buffer_entry(0, both, uniform_type),
                texture_entry(1, both),
                texture_entry(2, wgpu::ShaderStages::FRAGMENT),
                texture_entry(3, wgpu::ShaderStages::VERTEX),
            ],
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("shallow water draw pipeline layout"),
            bind_group_layouts: &[
                Some(water.frame),
                Some(water.caustics),
                Some(water.receive),
                Some(&group_layout),
            ],
            immediate_size: 0,
        });
        let compute = wgpu::ShaderStages::COMPUTE;
        let map_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("shallow water map layout"),
            entries: &[
                buffer_entry(0, compute, uniform_type),
                buffer_entry(1, compute, wgpu::BufferBindingType::Storage { read_only: true }),
                texture_entry(2, compute),
                storage_texture_entry(3, SURFACE_FORMAT),
                storage_texture_entry(4, DETAIL_FORMAT),
                buffer_entry(5, compute, wgpu::BufferBindingType::Storage { read_only: true }),
            ],
        });
        let map_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some(MAP_NAME),
            source: regia_render::wgsl_source(MAP_SHADER),
        });
        let map_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("shallow water map pipeline layout"),
            bind_group_layouts: &[Some(&map_layout)],
            immediate_size: 0,
        });
        let map_pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("shallow water map"),
            layout: Some(&map_pipeline_layout),
            module: &map_module,
            entry_point: Some("cs_shallow_map"),
            compilation_options: Default::default(),
            cache: regia_render::pipeline_cache::cache_for(device).as_deref(),
        });
        let uniform_buffer = |label, size: usize| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: size as u64,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        };
        let uniform = uniform_buffer("shallow water draw", size_of::<DrawUniform>());
        let map_uniform = uniform_buffer("shallow water map", size_of::<MapUniform>());
        if !passed(scope, "shallow water draw") {
            return None;
        }
        Some(Self {
            device: device.clone(),
            queue: queue.clone(),
            module,
            layout,
            group_layout,
            map_layout,
            map_pipeline,
            body_stride: water.body_stride,
            pairs: Vec::new(),
            fog: Vec::new(),
            surface: None,
            motion: None,
            uniform,
            map_uniform,
            maps: None,
            map_groups: Vec::new(),
            groups: [None, None],
            front: 0,
            feed,
            last_window: None,
            last_tick: None,
            pending: true,
            map_seconds: 0.0,
            chunks: Chunks::default(),
            ready: false,
            drawn: None,
            stats: ShallowDrawStats {
                pipelines: 1,
                ..ShallowDrawStats::default()
            },
        })
    }

    /// Takes the water of the next frame.
    pub fn set_feed(&mut self, feed: ShallowDrawFeed) {
        if !self.pending {
            // The newest map becomes the last one.
            self.last_window = Some(self.feed.window);
            self.front ^= 1;
        }
        if feed.sediment.is_some() && self.feed.sediment.is_none() {
            // A live window already knows its target formats. Prepare their fog pipelines
            // at the switch so entering the water never triggers a shader build.
            for index in 0..self.pairs.len() {
                let _ = self.fog_pipeline(self.pairs[index].0);
            }
        } else if feed.sediment.is_none() && self.feed.sediment.is_some() {
            self.map_groups.clear();
        }
        self.feed = feed;
        self.pending = true;
    }

    pub fn stats(&self) -> ShallowDrawStats {
        self.stats
    }

    pub fn note_time(&mut self, ms: f32, pixels: u32) {
        self.stats.gpu_ms = Some(ms);
        self.stats.gpu_ms_pixels = pixels;
    }

    /// Half a cell (m): the drawn area ends at the outermost cell centers, this far inside the window.
    pub fn half_cell(&self) -> f32 {
        0.5 * self.feed.window.cell_size
    }

    pub fn strip_width(&self) -> f32 {
        self.feed.strip_width()
    }

    /// Makes the textures for the feed's window size.
    fn fit_maps(&mut self) {
        let size = self.feed.window.size;
        if self.maps.as_ref().is_some_and(|maps| maps.size == size) {
            return;
        }
        let texture = |label, format| {
            self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width: size,
                    height: size,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::STORAGE_BINDING
                    | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            })
        };
        let chunk_bytes = u64::from((size / CHUNK_CELLS).pow(2)) * size_of::<[u32; 4]>() as u64;
        self.maps = Some(Maps {
            size,
            surface: std::array::from_fn(|_| texture("shallow water surface map", SURFACE_FORMAT)),
            detail: std::array::from_fn(|_| texture("shallow water detail map", DETAIL_FORMAT)),
            chunks: self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("shallow water chunks"),
                size: chunk_bytes,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }),
        });
        self.stats.gpu_bytes = u64::from(size).pow(2) * MAP_BYTES_PER_CELL
            + chunk_bytes
            + (size_of::<DrawUniform>() + size_of::<MapUniform>()) as u64;
        self.map_groups.clear();
        self.groups = [None, None];
        self.last_window = None;
        self.last_tick = None;
    }

    /// The window of the last map when the newest one can carry on from it.
    fn carried_from(&self) -> Option<ShallowWindow> {
        self.last_window.filter(|last| {
            let now = &self.feed.window;
            last.size == now.size
                && last.cell_size == now.cell_size
                && last.datum == now.datum
                && (0..2).all(|axis| (now.origin[axis] - last.origin[axis]).unsigned_abs() < now.size)
        })
    }

    fn write_map_uniform(&mut self, clock: &WaterClock) {
        let from = self.carried_from();
        let seconds = match self.last_tick {
            Some(tick) => (clock.tick.saturating_sub(tick) as f64 * clock.step_seconds)
                .clamp(0.0, MAX_MAP_SECONDS) as f32,
            None => 0.0,
        };
        self.last_tick = Some(clock.tick);
        self.map_seconds = if from.is_some() { seconds } else { 0.0 };
        let now = self.feed.window;
        let shift = from.map_or([0, 0], |last| {
            [now.origin[0] - last.origin[0], now.origin[1] - last.origin[1]]
        });
        let uniform = MapUniform {
            grid: [now.size as i32, i32::from(from.is_none()), shift[0], shift[1]],
            step: [
                now.cell_size,
                self.map_seconds,
                (-self.map_seconds / FOAM_SECONDS).exp(),
                FOAM_RATE,
            ],
            sediment: [
                if self.feed.sediment.is_some() { 1.0 } else { 0.0 },
                self.feed.turbidity,
                0.0,
                0.0,
            ],
        };
        self.queue
            .write_buffer(&self.map_uniform, 0, bytemuck::bytes_of(&uniform));
    }

    /// The compute bind group for the feed's cells and the front map.
    fn map_group(&mut self) -> Option<wgpu::BindGroup> {
        let front = self.front;
        let known = self.map_groups.iter().find(|(cells, sediment, map, _)| {
            *map == front && *cells == self.feed.cells && *sediment == self.feed.sediment
        });
        if let Some((_, _, _, group)) = known {
            return Some(group.clone());
        }
        let maps = self.maps.as_ref()?;
        let history = view_of(&maps.detail[front ^ 1]);
        let surface = view_of(&maps.surface[front]);
        let detail = view_of(&maps.detail[front]);
        let texture = |binding, view| wgpu::BindGroupEntry {
            binding,
            resource: wgpu::BindingResource::TextureView(view),
        };
        let group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("shallow water map"),
            layout: &self.map_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: self.map_uniform.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: self.feed.cells.as_entire_binding(),
                },
                texture(2, &history),
                texture(3, &surface),
                texture(4, &detail),
                wgpu::BindGroupEntry {
                    binding: 5,
                    // The clear shader path needs a valid binding but never reads it.
                    resource: self
                        .feed
                        .sediment
                        .as_ref()
                        .unwrap_or(&self.feed.cells)
                        .as_entire_binding(),
                },
            ],
        });
        // Two solver buffers and two maps; anything beyond that belongs to a solver that is gone.
        if self.map_groups.len() >= 4 {
            self.map_groups.clear();
        }
        self.map_groups.push((
            self.feed.cells.clone(),
            self.feed.sediment.clone(),
            front,
            group.clone(),
        ));
        Some(group)
    }

    fn draw_group(&mut self) -> Option<wgpu::BindGroup> {
        let front = self.front;
        if self.groups[front].is_none() {
            let maps = self.maps.as_ref()?;
            let surface = view_of(&maps.surface[front]);
            let detail = view_of(&maps.detail[front]);
            let before = view_of(&maps.surface[front ^ 1]);
            let texture = |binding, view| wgpu::BindGroupEntry {
                binding,
                resource: wgpu::BindingResource::TextureView(view),
            };
            self.groups[front] = Some(self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("shallow water draw"),
                layout: &self.group_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: self.uniform.as_entire_binding(),
                    },
                    texture(1, &surface),
                    texture(2, &detail),
                    texture(3, &before),
                ],
            }));
        }
        self.groups[front].clone()
    }

    /// Records the map pass. Running it again for the same feed writes the same maps.
    fn record_maps(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        timestamps: Option<wgpu::ComputePassTimestampWrites<'_>>,
    ) {
        let Some(group) = self.map_group() else { return };
        let groups = self.feed.window.size.div_ceil(MAP_WORKGROUP);
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("shallow water maps"),
            timestamp_writes: timestamps,
        });
        pass.set_pipeline(&self.map_pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.dispatch_workgroups(groups, groups, 1);
    }

    /// Updates the maps once per feed, and the uniform and the chunk list for this view.
    pub fn prepare(&mut self, encoder: &mut wgpu::CommandEncoder, view: &ShallowView<'_>) {
        let _span = tracing::info_span!("shallow_water_draw_prepare").entered();
        self.ready = false;
        self.stats.drawn_cells = 0;
        self.stats.triangles = 0;
        self.fit_maps();
        if self.pending {
            self.write_map_uniform(&view.clock);
            self.record_maps(encoder, None);
            self.pending = false;
        }
        let Some((body, cut)) = choose_neighbor(view.bodies, self.feed.sea_level) else {
            return;
        };
        let window = self.feed.window;
        let first = self.feed.first_cell();
        let from = self.carried_from();
        let before = from.map_or(first, |last| last.cell_center(0, 0));
        let rgba = |[r, g, b]: [f32; 3]| [r, g, b, 0.0];
        let uniform = DrawUniform {
            silt_absorb: rgba(regia_render::underwater_optics::SILT_ABSORB),
            silt_scatter: rgba(regia_render::underwater_optics::SILT_SCATTER),
            grid: [first[0], first[1], window.cell_size, window.size as f32],
            view: [
                window.datum,
                self.feed.strip_width(),
                view.debug,
                self.map_seconds,
            ],
            body: [body.flow[0], body.flow[1], body.level, 0.0],
            slots: [body.slot, cut, 0, 0],
            before: [before[0], before[1], 0.0, 0.0],
            before_view_proj: view.view_proj,
        };
        self.write_uniform(uniform);
        let planes = crate::water_body::cull::frustum_planes(&regia_core::glam::Mat4::from_cols_array_2d(
            &view.view_proj,
        ));
        self.chunks.list(&window, first, view.eye, view.low, |min, max| {
            !crate::water_body::cull::box_outside(&planes, min, max)
        });
        if self.chunks.list.is_empty() {
            return;
        }
        if let Some(maps) = &self.maps {
            self.queue
                .write_buffer(&maps.chunks, 0, bytemuck::cast_slice(&self.chunks.list));
        }
        self.stats.drawn_cells = self.chunks.list.len() as u32 * CHUNK_CELLS * CHUNK_CELLS;
        self.stats.triangles = self.chunks.triangles();
        self.ready = true;
    }

    fn write_uniform(&mut self, uniform: DrawUniform) {
        self.queue
            .write_buffer(&self.uniform, 0, bytemuck::bytes_of(&uniform));
        self.drawn = Some(uniform);
    }

    fn pipeline(
        &mut self,
        label: &str,
        entries: [&str; 2],
        target: wgpu::ColorTargetState,
        depth: Option<(bool, wgpu::CompareFunction)>,
    ) -> Option<wgpu::RenderPipeline> {
        let chunk_buffer = wgpu::VertexBufferLayout {
            array_stride: size_of::<[u32; 4]>() as u64,
            step_mode: wgpu::VertexStepMode::Instance,
            attributes: &CHUNK_ATTRIBUTES,
        };
        let body_buffer = wgpu::VertexBufferLayout {
            array_stride: self.body_stride,
            step_mode: wgpu::VertexStepMode::Vertex,
            attributes: &crate::water_body::WaterVertex::ATTRIBUTES,
        };
        let buffers: &[_] = match entries[0] {
            "vs_main" => &[Some(body_buffer)],
            "vs_shallow_bank" | "vs_fog" => &[],
            _ => &[Some(chunk_buffer)],
        };
        let scope = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let pipeline = self
            .device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(label),
                layout: Some(&self.layout),
                vertex: wgpu::VertexState {
                    module: &self.module,
                    entry_point: Some(entries[0]),
                    buffers,
                    compilation_options: Default::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: &self.module,
                    entry_point: Some(entries[1]),
                    targets: &[Some(target)],
                    compilation_options: Default::default(),
                }),
                primitive: wgpu::PrimitiveState {
                    topology: wgpu::PrimitiveTopology::TriangleList,
                    cull_mode: None,
                    ..Default::default()
                },
                depth_stencil: depth.map(|(write, compare)| wgpu::DepthStencilState {
                    format: wgpu::TextureFormat::Depth32Float,
                    depth_write_enabled: Some(write),
                    depth_compare: Some(compare),
                    stencil: wgpu::StencilState::default(),
                    bias: wgpu::DepthBiasState::default(),
                }),
                multisample: wgpu::MultisampleState::default(),
                multiview_mask: None,
                cache: regia_render::pipeline_cache::cache_for(&self.device).as_deref(),
            });
        if !passed(scope, label) {
            return None;
        }
        self.stats.pipelines += 1;
        Some(pipeline)
    }

    /// Makes the pipelines for `format`; `false` when the device refuses them.
    pub fn warm(&mut self, format: wgpu::TextureFormat) -> bool {
        self.pair(format).is_some() && (self.feed.sediment.is_none() || self.fog_pipeline(format).is_some())
    }

    /// Makes the pipelines that publish the surface to later layers; `false` when the device refuses them.
    pub fn warm_surface(&mut self) -> bool {
        self.surface_pair().is_some()
    }

    fn fog_pipeline(&mut self, format: wgpu::TextureFormat) -> Option<wgpu::RenderPipeline> {
        if let Some((_, pipeline)) = self.fog.iter().find(|(known, _)| *known == format) {
            return Some(pipeline.clone());
        }
        let pipeline = self.pipeline(
            "shallow water suspended grains",
            ["vs_fog", "fs_fog"],
            wgpu::ColorTargetState {
                format,
                blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                write_mask: wgpu::ColorWrites::ALL,
            },
            Some((false, wgpu::CompareFunction::Always)),
        )?;
        self.fog.push((format, pipeline.clone()));
        Some(pipeline)
    }

    /// The underwater pass with access to the window's optical load.
    pub(crate) fn sediment_fog(
        &mut self,
        format: wgpu::TextureFormat,
    ) -> Option<(wgpu::RenderPipeline, wgpu::BindGroup)> {
        if !self.ready || self.feed.sediment.is_none() {
            return None;
        }
        Some((self.fog_pipeline(format)?, self.draw_group()?))
    }

    fn pair(&mut self, format: wgpu::TextureFormat) -> Option<Pair> {
        if let Some((_, pair)) = self.pairs.iter().find(|(known, _)| *known == format) {
            return Some(pair.clone());
        }
        let target = wgpu::ColorTargetState {
            format,
            blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
            write_mask: wgpu::ColorWrites::ALL,
        };
        let depth = Some((false, wgpu::CompareFunction::Always));
        let pair = Pair {
            shared: self.pipeline(
                "water bodies beside shallow water",
                ["vs_main", "fs_shared"],
                target.clone(),
                depth,
            )?,
            flowing: self.pipeline(
                "shallow water",
                ["vs_shallow", "fs_shallow"],
                target.clone(),
                depth,
            )?,
            bank: Some(self.pipeline(
                "wet ground beside shallow water",
                ["vs_shallow_bank", "fs_shallow_bank"],
                target,
                depth,
            )?),
        };
        self.pairs.push((format, pair.clone()));
        Some(pair)
    }

    fn surface_pair(&mut self) -> Option<Pair> {
        if self.surface.is_none() {
            let target = wgpu::ColorTargetState::from(wgpu::TextureFormat::Rgba16Float);
            let depth = Some((true, wgpu::CompareFunction::Less));
            self.surface = Some(Pair {
                shared: self.pipeline(
                    "water surface beside shallow water",
                    ["vs_main", "fs_shared_surface"],
                    target.clone(),
                    depth,
                )?,
                flowing: self.pipeline(
                    "shallow water surface",
                    ["vs_shallow", "fs_shallow_surface"],
                    target,
                    depth,
                )?,
                bank: None,
            });
        }
        self.surface.clone()
    }

    /// Binds the pipeline for the bodies beside the window. `false` when there is nothing to draw of the window: the
    /// caller then draws the bodies as without it.
    pub fn begin(&mut self, pass: &mut wgpu::RenderPass<'_>, target: ShallowTarget) -> bool {
        if !self.ready {
            return false;
        }
        let (Some(pair), Some(group)) = (self.pair_for(target), self.draw_group()) else {
            return false;
        };
        pass.set_pipeline(&pair.shared);
        pass.set_bind_group(3, &group, &[]);
        true
    }

    fn pair_for(&mut self, target: ShallowTarget) -> Option<Pair> {
        match target {
            ShallowTarget::Color(format) => self.pair(format),
            ShallowTarget::Surface => self.surface_pair(),
        }
    }

    /// Draws the window.
    pub fn draw(&mut self, pass: &mut wgpu::RenderPass<'_>, target: ShallowTarget, groups: &WaterGroups<'_>) {
        if !self.ready {
            return;
        }
        let _span = tracing::info_span!("shallow_water_draw").entered();
        if let Some(pair) = self.pair_for(target) {
            self.draw_pair(pass, &pair, groups);
        }
    }

    /// The wet ground first: water in front of it goes over it.
    fn draw_pair(&mut self, pass: &mut wgpu::RenderPass<'_>, pair: &Pair, groups: &WaterGroups<'_>) {
        if let (Some(bank), Some(group)) = (&pair.bank, self.draw_group()) {
            pass.set_pipeline(bank);
            groups.bind(pass);
            pass.set_bind_group(3, &group, &[]);
            pass.draw(0..3, 0..1);
        }
        self.draw_chunks(pass, &pair.flowing, groups);
    }

    fn draw_chunks(
        &mut self,
        pass: &mut wgpu::RenderPass<'_>,
        pipeline: &wgpu::RenderPipeline,
        groups: &WaterGroups<'_>,
    ) {
        let Some(group) = self.draw_group() else { return };
        let Some(maps) = &self.maps else { return };
        pass.set_pipeline(pipeline);
        groups.bind(pass);
        pass.set_bind_group(3, &group, &[]);
        pass.set_vertex_buffer(0, maps.chunks.slice(..));
        for (level, run) in self.chunks.runs.iter().enumerate() {
            if !run.is_empty() {
                pass.draw(0..Chunks::vertices(level), run.clone());
            }
        }
    }

    /// Records the maps and the draw alone between two timestamps. `false` when nothing is drawn.
    pub fn record_timed(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        queries: &wgpu::QuerySet,
        [color, depth]: [&wgpu::TextureView; 2],
        format: wgpu::TextureFormat,
        groups: &WaterGroups<'_>,
    ) -> bool {
        if !self.ready {
            return false;
        }
        let Some(pair) = self.pair(format) else {
            return false;
        };
        self.record_maps(
            encoder,
            Some(wgpu::ComputePassTimestampWrites {
                query_set: queries,
                beginning_of_pass_write_index: Some(0),
                end_of_pass_write_index: None,
            }),
        );
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("shallow water timing"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: color,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Discard,
                },
            })],
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: depth,
                depth_ops: None,
                stencil_ops: None,
            }),
            timestamp_writes: Some(wgpu::RenderPassTimestampWrites {
                query_set: queries,
                beginning_of_pass_write_index: None,
                end_of_pass_write_index: Some(1),
            }),
            occlusion_query_set: None,
            multiview_mask: None,
        });
        self.draw_pair(&mut pass, &pair, groups);
        true
    }

    /// Records the window's screen motion since the frame seen through `before_view_proj` into `target`
    /// ([`MOTION_FORMAT`], the size of the view). Pixels without its water keep what they hold.
    pub fn record_motion(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        before_view_proj: [[f32; 4]; 4],
        groups: &WaterGroups<'_>,
    ) -> bool {
        let Some(mut uniform) = self.drawn.filter(|_| self.ready) else {
            return false;
        };
        if self.motion.is_none() {
            self.motion = self.pipeline(
                "shallow water motion",
                ["vs_shallow", "fs_shallow_motion"],
                MOTION_FORMAT.into(),
                None,
            );
        }
        let Some(pipeline) = self.motion.clone() else {
            return false;
        };
        uniform.before_view_proj = before_view_proj;
        self.write_uniform(uniform);
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("shallow water motion"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Load,
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        self.draw_chunks(&mut pass, &pipeline, groups);
        true
    }

    /// Waits for the GPU and copies the newest maps back.
    pub fn read_maps(&self) -> Result<Option<ShallowMaps>, regia_render::RenderError> {
        let Some(maps) = self.maps.as_ref().filter(|_| !self.pending) else {
            return Ok(None);
        };
        let surface = self.read_texture(&maps.surface[self.front], 16)?;
        let detail = self.read_texture(&maps.detail[self.front], 8)?;
        Ok(Some(ShallowMaps {
            window: self.feed.window,
            surface: bytemuck::pod_collect_to_vec(&surface),
            detail: detail
                .as_chunks::<8>()
                .0
                .iter()
                .map(|texel| {
                    std::array::from_fn(|c| {
                        crate::gpu::vt::f16_to_f32(u16::from_le_bytes([texel[2 * c], texel[2 * c + 1]]))
                    })
                })
                .collect(),
        }))
    }

    /// The texels of a square map without row padding.
    fn read_texture(
        &self,
        texture: &wgpu::Texture,
        texel: u32,
    ) -> Result<Vec<u8>, regia_render::RenderError> {
        let side = texture.width();
        let row = side * texel;
        let padded = row.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let staging = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("shallow water map readback"),
            size: u64::from(padded) * u64::from(side),
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("shallow water map readback"),
            });
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &staging,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded),
                    rows_per_image: Some(side),
                },
            },
            texture.size(),
        );
        self.queue.submit([encoder.finish()]);
        let data = super::gpu::map_and_read(&self.device, &staging)?;
        Ok(data
            .chunks_exact(padded as usize)
            .flat_map(|line| &line[..row as usize])
            .copied()
            .collect())
    }
}

/// What [`ShallowDraw::draw`] draws into.
#[derive(Debug, Clone, Copy)]
pub(crate) enum ShallowTarget {
    /// The picture, in this format.
    Color(wgpu::TextureFormat),
    /// The surface depth and optics that later layers read.
    Surface,
}

/// Rust and WGSL struct pairs of the draw.
pub(crate) fn contract_rows() -> Vec<regia_render::ContractRow> {
    vec![
        // The struct lives in `shallow_water_draw.wgsl`, which is only compiled inside the water shader: the checker
        // names a composed module after its first file.
        regia_render::contract_row!(
            "water_body.wgsl",
            "ShallowDraw",
            DrawUniform {
                grid,
                view,
                body,
                slots,
                before,
                before_view_proj,
                silt_absorb,
                silt_scatter
            }
        ),
        regia_render::contract_row!(
            "shallow_map.wgsl",
            "ShallowMap",
            MapUniform { grid, step, sediment }
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    const WATER_SHADER: &str = include_str!("../water_body/water_body.wgsl");

    fn window(size: u32) -> ShallowWindow {
        ShallowWindow {
            origin: [0, 0],
            size,
            cell_size: 0.5,
            datum: 0.0,
        }
    }

    fn listed(size: u32, eye: [f32; 3], coarser: bool) -> Chunks {
        let mut chunks = Chunks::default();
        chunks.list(&window(size), [0.25, 0.25], eye, coarser, |_, _| true);
        chunks
    }

    #[test]
    fn the_draw_shader_parses_and_passes_dx12_checks() {
        let flowing = flowing_source(WATER_SHADER).expect("every hook is there once");
        for (name, source) in [
            ("shallow_water_draw.wgsl", flowing.as_str()),
            (MAP_NAME, MAP_SHADER),
        ] {
            let module = naga::front::wgsl::parse_str(source)
                .unwrap_or_else(|error| panic!("{}", error.emit_to_string(source)));
            naga::valid::Validator::new(
                naga::valid::ValidationFlags::all(),
                naga::valid::Capabilities::all(),
            )
            .validate(&module)
            .unwrap_or_else(|error| panic!("{}", error.emit_to_string(source)));
            let layout = regia_render::wgsl_function_layout_errors(name, source).expect("layout check runs");
            assert!(layout.is_empty(), "{layout:?}");
            let dx12 = regia_render::shader_hlsl::wgsl_dx12_problems(&[(name, source)]);
            assert!(dx12.is_empty(), "{dx12:?}");
        }
    }

    #[test]
    fn a_missing_or_doubled_hook_is_an_error() {
        let missing = WATER_SHADER.replace("// @shallow-carry", "// gone");
        assert!(flowing_source(&missing).is_err_and(|error| error.contains("holds 0")));
        let doubled = format!("{WATER_SHADER}\n    // @shallow-carry\n");
        assert!(flowing_source(&doubled).is_err_and(|error| error.contains("holds 2")));
    }

    #[test]
    fn every_cell_is_drawn_once_and_detail_falls_with_distance() {
        let chunks = listed(1024, [2.0, 3.0, 2.0], false);
        assert_eq!(chunks.list.len(), 64 * 64);
        let mut seen: Vec<_> = chunks.list.iter().map(|chunk| [chunk[0], chunk[1]]).collect();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), 64 * 64);
        assert!(chunks.runs.iter().all(|run| !run.is_empty()));
        for (level, run) in chunks.runs.iter().enumerate() {
            for chunk in &chunks.list[run.start as usize..run.end as usize] {
                assert_eq!(chunk[2], 1 << level);
            }
        }
        let full = 64 * 64 * 2 * CHUNK_CELLS * CHUNK_CELLS;
        assert!(chunks.triangles() < full / 4, "{} of {full}", chunks.triangles());
        assert!(listed(1024, [2.0, 3.0, 2.0], true).triangles() < chunks.triangles());
    }

    #[test]
    fn chunks_name_the_detail_of_their_neighbors() {
        let chunks = listed(1024, [2.0, 3.0, 2.0], false);
        let find = |x: u32, z: u32| chunks.list.iter().find(|chunk| chunk[0] == x && chunk[1] == z);
        for chunk in &chunks.list {
            let [x, z, stride, edges] = *chunk;
            for (edge, beside) in [
                x.checked_sub(1).map(|x| (x, z)),
                Some((x + 1, z)),
                z.checked_sub(1).map(|z| (x, z)),
                Some((x, z + 1)),
            ]
            .into_iter()
            .enumerate()
            {
                let expected = beside
                    .and_then(|(x, z)| find(x, z))
                    .map_or(stride, |other| other[2]);
                assert_eq!(
                    1 << ((edges >> (2 * edge)) & 3),
                    expected,
                    "{chunk:?} edge {edge}"
                );
            }
        }
    }

    #[test]
    fn the_sea_lends_its_shading_and_other_lakes_stay() {
        let body = |slot, level, sea, flat| Neighbor {
            slot,
            level,
            flow: [0.0; 2],
            sea,
            flat,
        };
        let river = body(0, 0.0, false, false);
        let pond = body(1, 0.2, false, true);
        let sea = body(2, 0.0, true, true);
        let tarn = body(3, 40.0, false, true);
        let all = [river, pond, sea, tarn];
        assert_eq!(choose_neighbor(&all, Some(0.0)), Some((sea, 0b0110)));
        assert_eq!(choose_neighbor(&all[..2], Some(0.0)), Some((pond, 0b0010)));
        assert_eq!(choose_neighbor(&[river, tarn], Some(0.0)), Some((tarn, 0)));
        assert_eq!(
            choose_neighbor(&[pond, tarn], None).map(|(_, cut)| cut),
            Some(0b1010)
        );
        assert_eq!(choose_neighbor(&[], None), None);
    }
}
