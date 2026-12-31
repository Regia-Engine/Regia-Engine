// SPDX-License-Identifier: MPL-2.0
//! Screen-space heat haze above lava (ADR-16606).
//!
//! The pass sits at [`GraphSlot::BeforePost`] and offsets scene-linear texels by a scrolling
//! value noise. The offset scale is `weight * strength * `[`MAX_OFFSET_PX`] pixels. `weight` is
//! the hottest column the view ray meets strictly before the depth hit. A hit on the crust
//! (within [`CRUST_EPS_M`] of the surface and inside the column radius) stays sharp. An offset
//! shorter than a quarter pixel is discarded, so an unchanged texel keeps the loaded bytes.
//!
//! Strength `0`, or a frame with no column, records nothing and [`LavaHazePass::writes_color`]
//! is false, so the frame does not copy the HDR target. The noise and the ray test are the same
//! formulas as `lava_haze.wgsl`. Integer lattice hashes use wrapping `u32` arithmetic.

use std::sync::{Mutex, OnceLock};

use crate::device::TrackedDevice;
use crate::{FramePass, FramePassContext, FrameRenderer, GraphSlot, SlotColorSpace};

/// Pass name in the frame graph (`render.graph`).
pub const LAVA_HAZE_PASS_NAME: &str = "lava_heat_haze";

/// Columns one frame publishes. Later columns are dropped.
pub const MAX_COLUMNS: usize = 32;

/// Default height of the hot air above the surface (m).
pub const COLUMN_HEIGHT_M: f32 = 4.0;

/// Pixel offset at weight 1 and strength 1. Strength is clamped to 0..=4.
pub const MAX_OFFSET_PX: f32 = 8.0;

/// A depth hit this close to the surface, inside the radius, is crust and is not distorted (m).
pub const CRUST_EPS_M: f32 = 0.05;

/// FNV-1a 64 of 64 zero bytes. An idle offset field hashes to this.
pub const ZERO_OFFSET_FIELD_FNV: u64 = 13_380_826_962_402_805_797;

const FNV_BASIS: u64 = 14_695_981_039_346_656_037;
const FNV_PRIME: u64 = 1_099_511_628_211;
const HASH_SALT_X: u32 = 0xA1;
const HASH_SALT_Y: u32 = 0xB2;
const T_EPS: f32 = 1.0e-3;
const Y_EPS: f32 = 1.0e-4;

/// One hot column the pass tests against the view ray.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LavaHazeColumn {
    /// World x and z of the column axis (m).
    pub center_xz: [f32; 2],
    /// World height of the lava surface (m).
    pub surface_y: f32,
    /// Horizontal radius of the hot air (m).
    pub radius_m: f32,
    /// Height of the hot air above `surface_y` (m).
    pub height_m: f32,
    /// Heat weight, 0..=1. `0` does not distort.
    pub haze: f32,
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct GpuColumn {
    center_xz_y_r: [f32; 4],
    height_haze: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct GpuHaze {
    inv_view_proj: [[f32; 4]; 4],
    eye_strength: [f32; 4],
    screen: [f32; 4],
    params: [f32; 4],
    viewport: [f32; 4],
    columns: [GpuColumn; MAX_COLUMNS],
}

const _: () = assert!(std::mem::size_of::<GpuHaze>() == 1152);

/// The rows of `lava_haze.wgsl` for the shader contract check.
pub(crate) fn contract_rows() -> Vec<crate::ContractRow> {
    vec![crate::contract_row!(
        "lava_haze.wgsl",
        "Haze",
        GpuHaze {
            inv_view_proj,
            eye_strength,
            screen,
            params,
            viewport,
            columns
        }
    )]
}

struct Published {
    columns: Vec<LavaHazeColumn>,
    strength: f32,
    seconds: f32,
}

fn published() -> &'static Mutex<Published> {
    static STATE: OnceLock<Mutex<Published>> = OnceLock::new();
    STATE.get_or_init(|| {
        Mutex::new(Published {
            columns: Vec::new(),
            strength: 0.0,
            seconds: 0.0,
        })
    })
}

fn lock_published() -> std::sync::MutexGuard<'static, Published> {
    published().lock().unwrap_or_else(|err| err.into_inner())
}

/// The timestamp query set of one pass and the buffers its result goes through.
struct Stamp {
    queries: wgpu::QuerySet,
    resolve: wgpu::Buffer,
    readback: wgpu::Buffer,
}

/// The readback of the pass that wrote timestamps last, with the device that owns it: only that
/// device can complete a map of the buffer.
struct LastStamp {
    device: wgpu::Device,
    readback: wgpu::Buffer,
}

fn last_stamp() -> std::sync::MutexGuard<'static, Option<LastStamp>> {
    static LAST: Mutex<Option<LastStamp>> = Mutex::new(None);
    LAST.lock().unwrap_or_else(|err| err.into_inner())
}

/// Replaces the columns, strength and clock the next haze pass reads.
///
/// Non-finite values are dropped. `strength` is clamped to 0..=4. At most [`MAX_COLUMNS`]
/// finite columns with a positive radius and haze are kept, in order.
pub fn publish(columns: &[LavaHazeColumn], strength: f32, seconds: f32) {
    let mut state = lock_published();
    state.columns.clear();
    for column in columns.iter().take(MAX_COLUMNS) {
        if let Some(column) = sanitize(*column) {
            state.columns.push(column);
        }
    }
    state.strength = if strength.is_finite() {
        strength.clamp(0.0, 4.0)
    } else {
        0.0
    };
    state.seconds = if seconds.is_finite() { seconds } else { 0.0 };
}

fn sanitize(column: LavaHazeColumn) -> Option<LavaHazeColumn> {
    if !column.center_xz.iter().all(|c| c.is_finite())
        || !column.surface_y.is_finite()
        || !column.radius_m.is_finite()
        || column.radius_m <= 0.0
        || !column.haze.is_finite()
        || column.haze <= 0.0
    {
        return None;
    }
    let height_m = if column.height_m.is_finite() && column.height_m > 0.0 {
        column.height_m
    } else {
        COLUMN_HEIGHT_M
    };
    Some(LavaHazeColumn {
        haze: column.haze.clamp(0.0, 1.0),
        height_m,
        ..column
    })
}

fn is_active() -> bool {
    let state = lock_published();
    state.strength > 0.0 && !state.columns.is_empty()
}

/// FNV-1a 64 over `bytes` (basis `14695981039346656037`, prime `1099511628211`).
#[must_use]
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash = FNV_BASIS;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

/// Lattice value in −1..=1. `x` and `y` are the integer cell. `salt` selects the axis.
///
/// `n = (x as u32) * 374761393 ^ (y as u32) * 668265263 ^ salt`, then `n *= 1274126177`,
/// `n ^= n >> 16`, and `((n >> 8) as f32 / 16777216) * 2 - 1`. Multiplication wraps.
#[must_use]
pub fn hash_axis(x: i32, y: i32, salt: u32) -> f32 {
    let mut n = (x as u32).wrapping_mul(374_761_393) ^ (y as u32).wrapping_mul(668_265_263) ^ salt;
    n = n.wrapping_mul(1_274_126_177);
    n ^= n >> 16;
    ((n >> 8) as f32 / 16_777_216.0) * 2.0 - 1.0
}

fn fade(t: f32) -> f32 {
    t * t * (3.0 - 2.0 * t)
}

/// Value noise in about −1..=1. Lattice coordinates are `floor` then `i32` (the floor is already
/// integral, so the cast does not truncate a fractional part).
#[must_use]
pub fn value_noise(p: [f32; 2], salt: u32) -> f32 {
    let x0 = p[0].floor() as i32;
    let y0 = p[1].floor() as i32;
    let tx = p[0] - x0 as f32;
    let ty = p[1] - y0 as f32;
    let sx = fade(tx);
    let sy = fade(ty);
    let v00 = hash_axis(x0, y0, salt);
    let v10 = hash_axis(x0 + 1, y0, salt);
    let v01 = hash_axis(x0, y0 + 1, salt);
    let v11 = hash_axis(x0 + 1, y0 + 1, salt);
    let a = v00 + (v10 - v00) * sx;
    let b = v01 + (v11 - v01) * sx;
    a + (b - a) * sy
}

/// Pixel offset at screen `uv` (0..=1), `seconds` into the scroll, for `weight` and `strength`.
///
/// The sample point is `uv * 6 + [seconds * 0.17, seconds * 0.11]`. The two axes use salts
/// `0xA1` and `0xB2`. The scale is `weight` clamped to 0..=1, times `strength` clamped to 0..=4,
/// times [`MAX_OFFSET_PX`].
#[must_use]
pub fn distortion_offset(uv: [f32; 2], seconds: f32, weight: f32, strength: f32) -> [f32; 2] {
    let p = [uv[0] * 6.0 + seconds * 0.17, uv[1] * 6.0 + seconds * 0.11];
    let scale = weight.clamp(0.0, 1.0) * strength.clamp(0.0, 4.0) * MAX_OFFSET_PX;
    [
        value_noise(p, HASH_SALT_X) * scale,
        value_noise(p, HASH_SALT_Y) * scale,
    ]
}

fn intervals_overlap(a0: f32, a1: f32, b0: f32, b1: f32) -> bool {
    a0 < b1 && b0 < a1
}

fn y_slab(eye_y: f32, dir_y: f32, y0: f32, y1: f32) -> Option<(f32, f32)> {
    if y1 <= y0 {
        return None;
    }
    if dir_y.abs() < 1.0e-8 {
        return (eye_y > y0 && eye_y < y1).then_some((f32::NEG_INFINITY, f32::INFINITY));
    }
    let ta = (y0 - eye_y) / dir_y;
    let tb = (y1 - eye_y) / dir_y;
    Some((ta.min(tb), ta.max(tb)))
}

fn cylinder_t(eye: [f32; 3], dir: [f32; 3], center: [f32; 2], radius: f32) -> Option<(f32, f32)> {
    let ox = eye[0] - center[0];
    let oz = eye[2] - center[1];
    let a = dir[0] * dir[0] + dir[2] * dir[2];
    let c = ox * ox + oz * oz - radius * radius;
    if a < 1.0e-12 {
        return (c <= 0.0).then_some((f32::NEG_INFINITY, f32::INFINITY));
    }
    let b = 2.0 * (ox * dir[0] + oz * dir[2]);
    let disc = b * b - 4.0 * a * c;
    if disc < 0.0 {
        return None;
    }
    let s = disc.sqrt();
    let inv = 0.5 / a;
    let t0 = (-b - s) * inv;
    let t1 = (-b + s) * inv;
    Some((t0.min(t1), t0.max(t1)))
}

/// Heat weight of one column for the segment from `eye` to `hit`.
///
/// The ray is `eye + t * (hit - eye)`. The weight is `column.haze` when some `t` in
/// `(0.001, 0.999)` lies in the open slab `(surface + 0.05, surface + height)` and inside the
/// xz radius. A hit on the crust (`|hit.y - surface| <= 0.05` and inside the radius) is 0.
/// Non-finite input is 0.
#[must_use]
pub fn column_weight(eye: [f32; 3], hit: [f32; 3], column: &LavaHazeColumn) -> f32 {
    if !eye.iter().chain(hit.iter()).all(|c| c.is_finite()) {
        return 0.0;
    }
    let Some(column) = sanitize(*column) else {
        return 0.0;
    };
    let dx = hit[0] - column.center_xz[0];
    let dz = hit[2] - column.center_xz[1];
    if dx * dx + dz * dz <= column.radius_m * column.radius_m
        && (hit[1] - column.surface_y).abs() <= CRUST_EPS_M
    {
        return 0.0;
    }
    let dir = [hit[0] - eye[0], hit[1] - eye[1], hit[2] - eye[2]];
    let y0 = column.surface_y + CRUST_EPS_M + Y_EPS;
    let y1 = column.surface_y + column.height_m - Y_EPS;
    let Some((yt0, yt1)) = y_slab(eye[1], dir[1], y0, y1) else {
        return 0.0;
    };
    let Some((ct0, ct1)) = cylinder_t(eye, dir, column.center_xz, column.radius_m) else {
        return 0.0;
    };
    let t0 = yt0.max(ct0).max(T_EPS);
    let t1 = yt1.min(ct1).min(1.0 - T_EPS);
    if t1 <= t0 || !intervals_overlap(t0, t1, T_EPS, 1.0 - T_EPS) {
        0.0
    } else {
        column.haze
    }
}

/// Hottest column along `eye` → `hit`, or 0 when none qualify.
#[must_use]
pub fn heat_weight(eye: [f32; 3], hit: [f32; 3], columns: &[LavaHazeColumn]) -> f32 {
    columns
        .iter()
        .fold(0.0, |best, column| best.max(column_weight(eye, hit, column)))
}

struct CopyTex {
    size: wgpu::Extent3d,
    format: wgpu::TextureFormat,
    texture: wgpu::Texture,
    view: wgpu::TextureView,
}

struct Gpu {
    layout: wgpu::BindGroupLayout,
    /// The colour format `pipeline` draws into.
    format: wgpu::TextureFormat,
    pipeline: wgpu::RenderPipeline,
    sampler: wgpu::Sampler,
    uniform: wgpu::Buffer,
    copy: Option<CopyTex>,
    /// `None` when the device has no timestamps inside passes.
    stamp: Option<Stamp>,
}

/// The before-post heat-haze pass. Idle frames record nothing.
#[derive(Default)]
pub struct LavaHazePass {
    gpu: Option<Gpu>,
}

impl LavaHazePass {
    /// A pass with no GPU resources yet. The first active frame builds them.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn ensure(&mut self, device: &TrackedDevice, format: wgpu::TextureFormat) -> Result<(), String> {
        if self.gpu.as_ref().is_some_and(|gpu| gpu.format == format) {
            return Ok(());
        }
        if !matches!(
            format,
            wgpu::TextureFormat::Rgba16Float | wgpu::TextureFormat::Rg11b10Ufloat
        ) {
            return Err(format!("lava heat haze: unsupported HDR format {format:?}"));
        }
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("lava_haze.wgsl"),
            source: wgpu::ShaderSource::Wgsl(include_str!("../shaders/lava_haze.wgsl").into()),
        });
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("lava heat haze"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Depth,
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: std::num::NonZeroU64::new(std::mem::size_of::<GpuHaze>() as u64),
                    },
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("lava heat haze"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("lava heat haze"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: crate::pipeline_cache::cache_for(device).as_deref(),
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("lava heat haze"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            ..Default::default()
        });
        let uniform = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("lava heat haze"),
            size: std::mem::size_of::<GpuHaze>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        self.gpu = Some(Gpu {
            layout,
            format,
            pipeline,
            sampler,
            uniform,
            copy: None,
            stamp: create_stamp(device),
        });
        Ok(())
    }

    fn copy_color(&mut self, ctx: &mut FramePassContext<'_>) -> Option<wgpu::TextureView> {
        let gpu = self.gpu.as_mut()?;
        let source = ctx.color.texture();
        if !source.usage().contains(wgpu::TextureUsages::COPY_SRC)
            || source.sample_count() != 1
            || source.mip_level_count() != 1
            || source.depth_or_array_layers() != 1
        {
            return None;
        }
        let size = source.size();
        let format = source.format();
        let reuse = gpu
            .copy
            .as_ref()
            .is_some_and(|copy| copy.size == size && copy.format == format);
        if !reuse {
            let texture = ctx.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("lava heat haze copy"),
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            gpu.copy = Some(CopyTex {
                size,
                format,
                texture,
                view,
            });
        }
        let copy = gpu.copy.as_ref()?;
        ctx.encoder.copy_texture_to_texture(
            source.as_image_copy(),
            copy.texture.as_image_copy(),
            wgpu::Extent3d {
                width: size.width,
                height: size.height,
                depth_or_array_layers: 1,
            },
        );
        Some(copy.view.clone())
    }
}

/// The timestamp objects of a pass on `device`; `None` when it cannot time inside passes.
fn create_stamp(device: &TrackedDevice) -> Option<Stamp> {
    let features = device.features();
    if !features.contains(wgpu::Features::TIMESTAMP_QUERY | wgpu::Features::TIMESTAMP_QUERY_INSIDE_PASSES) {
        return None;
    }
    let queries = device.create_query_set(&wgpu::QuerySetDescriptor {
        label: Some("lava heat haze time"),
        ty: wgpu::QueryType::Timestamp,
        count: 2,
    });
    let resolve = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("lava heat haze time resolve"),
        size: 16,
        usage: wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    });
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("lava heat haze time readback"),
        size: 16,
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    Some(Stamp {
        queries,
        resolve,
        readback,
    })
}

/// GPU milliseconds of the last haze pass that wrote timestamps, if the device supports
/// `TIMESTAMP_QUERY` inside passes and a pass has finished. `None` when timing is unavailable,
/// no timed pass has been recorded, or the last one ran on another device than `device`.
#[must_use]
pub fn read_last_pass_ms(device: &wgpu::Device, queue: &wgpu::Queue) -> Option<f32> {
    let last = last_stamp();
    // A map completes only on a poll of the device that owns the buffer.
    let stamp = last.as_ref().filter(|stamp| stamp.device == *device)?;
    let (tx, rx) = std::sync::mpsc::channel();
    let slice = stamp.readback.slice(..);
    slice.map_async(wgpu::MapMode::Read, move |result| {
        let _ = tx.send(result);
    });
    let stamps = (|| {
        device.poll(wgpu::PollType::wait_indefinitely()).ok()?;
        rx.recv().ok()?.ok()?;
        let data = slice.get_mapped_range().ok()?;
        let (chunks, _) = data.as_chunks::<8>();
        if chunks.len() < 2 {
            return None;
        }
        let t0 = u64::from_le_bytes(chunks[0]);
        let t1 = u64::from_le_bytes(chunks[1]);
        Some((t0, t1))
    })();
    stamp.readback.unmap();
    let (t0, t1) = stamps?;
    let period = queue.get_timestamp_period();
    Some(t1.saturating_sub(t0) as f32 * period / 1_000_000.0)
}

impl FramePass for LavaHazePass {
    fn name(&self) -> &str {
        LAVA_HAZE_PASS_NAME
    }

    fn slot(&self) -> GraphSlot {
        GraphSlot::BeforePost
    }

    fn reads(&self) -> &[&'static str] {
        &["color", "depth"]
    }

    fn writes(&self) -> &[&'static str] {
        &["color"]
    }

    fn writes_color(&self, _post: Option<&crate::PostSettings>) -> bool {
        is_active()
    }

    fn capture_snapshot(&self) -> Option<Box<dyn FramePass>> {
        Some(Box::new(LavaHazePass::new()))
    }

    fn record(&mut self, ctx: &mut FramePassContext<'_>) -> Result<(), String> {
        if !is_active() {
            return Ok(());
        }
        let _span = tracing::info_span!("lava_heat_haze").entered();
        if ctx.color_space != SlotColorSpace::SceneLinearHdr {
            return Ok(());
        }
        if !matches!(
            ctx.color_format,
            wgpu::TextureFormat::Rgba16Float | wgpu::TextureFormat::Rg11b10Ufloat
        ) {
            return Ok(());
        }
        if ctx.depth_multisampled || ctx.depth.texture().sample_count() != 1 {
            return Ok(());
        }
        let depth_format = ctx.depth.texture().format();
        if !matches!(
            depth_format,
            wgpu::TextureFormat::Depth16Unorm
                | wgpu::TextureFormat::Depth24Plus
                | wgpu::TextureFormat::Depth24PlusStencil8
                | wgpu::TextureFormat::Depth32Float
                | wgpu::TextureFormat::Depth32FloatStencil8
        ) {
            return Ok(());
        }
        let det = ctx.clip_from_world.determinant();
        if !det.is_finite() || det.abs() < 1.0e-12 {
            return Ok(());
        }
        let inv = ctx.clip_from_world.inverse();
        self.ensure(ctx.device, ctx.color_format)?;
        let Some(copy) = self.copy_color(ctx) else {
            return Ok(());
        };
        let (strength, seconds, columns) = {
            let state = lock_published();
            (state.strength, state.seconds, state.columns.clone())
        };
        let mut gpu_columns = [GpuColumn {
            center_xz_y_r: [0.0; 4],
            height_haze: [0.0; 4],
        }; MAX_COLUMNS];
        for (slot, column) in columns.iter().take(MAX_COLUMNS).enumerate() {
            gpu_columns[slot] = GpuColumn {
                center_xz_y_r: [
                    column.center_xz[0],
                    column.center_xz[1],
                    column.surface_y,
                    column.radius_m,
                ],
                height_haze: [column.height_m, column.haze, 0.0, 0.0],
            };
        }
        let (width, height) = ctx.color_size;
        let params = GpuHaze {
            inv_view_proj: inv.to_cols_array_2d(),
            eye_strength: [ctx.eye[0], ctx.eye[1], ctx.eye[2], strength],
            screen: [
                width as f32,
                height as f32,
                1.0 / width.max(1) as f32,
                1.0 / height.max(1) as f32,
            ],
            params: [seconds, columns.len() as f32, MAX_OFFSET_PX, 0.0],
            viewport: ctx.viewport,
            columns: gpu_columns,
        };
        let gpu = self.gpu.as_ref().ok_or("lava heat haze resources missing")?;
        ctx.write_buffer(&gpu.uniform, 0, bytemuck::bytes_of(&params));
        let bind = ctx.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("lava heat haze"),
            layout: &gpu.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&copy),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&gpu.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(ctx.depth),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: gpu.uniform.as_entire_binding(),
                },
            ],
        });
        {
            let mut pass = ctx.encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("lava heat haze"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: ctx.color,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: gpu.stamp.as_ref().map(|stamp| wgpu::RenderPassTimestampWrites {
                    query_set: &stamp.queries,
                    beginning_of_pass_write_index: Some(0),
                    end_of_pass_write_index: Some(1),
                }),
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&gpu.pipeline);
            pass.set_bind_group(0, &bind, &[]);
            pass.draw(0..3, 0..1);
        }
        if let Some(stamp) = gpu.stamp.as_ref() {
            ctx.encoder
                .resolve_query_set(&stamp.queries, 0..2, &stamp.resolve, 0);
            ctx.encoder
                .copy_buffer_to_buffer(&stamp.resolve, 0, &stamp.readback, 0, 16);
            let mut last = last_stamp();
            if last.as_ref().is_none_or(|last| last.readback != stamp.readback) {
                *last = Some(LastStamp {
                    device: (**ctx.device).clone(),
                    readback: stamp.readback.clone(),
                });
            }
        }
        Ok(())
    }
}

impl FrameRenderer {
    /// Registers [`LavaHazePass`] when it is not registered yet. An idle frame (strength 0 or
    /// no column) records nothing. Returns `true` when this call registered it.
    pub fn enable_lava_haze(&mut self) -> bool {
        if self
            .registered_passes()
            .iter()
            .any(|name| name == LAVA_HAZE_PASS_NAME)
        {
            return false;
        }
        self.register_pass(Box::new(LavaHazePass::new())).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RenderDevice, RenderProfile, RenderProfilePreset, RenderSettings};
    use regia_core::glam::camera::rh::proj::directx::perspective;
    use regia_core::glam::camera::rh::view::look_at_mat4;
    use regia_core::glam::{Mat4, Vec3};

    /// The published columns and the last pass time are process-wide: one GPU test at a time.
    static SERIAL: Mutex<()> = Mutex::new(());

    const SIDE: u32 = 64;
    const EYE: [f32; 3] = [0.0, 1.5, 10.0];

    /// One hot column on the world axis, 4 m wide and 4 m high.
    fn publish_axis_column() {
        let column = LavaHazeColumn {
            center_xz: [0.0, 0.0],
            surface_y: 0.0,
            radius_m: 2.0,
            height_m: 4.0,
            haze: 1.0,
        };
        publish(&[column], 4.0, 1.25);
    }

    /// A camera at [`EYE`] that looks down -Z, so the column stands in the middle of the view.
    fn camera() -> Mat4 {
        let eye = Vec3::from(EYE);
        perspective(0.9, 1.0, 0.1, 100.0) * look_at_mat4(eye, eye - Vec3::Z, Vec3::Y)
    }

    /// An HDR target and the depth it was drawn with.
    struct Target {
        color_view: wgpu::TextureView,
        depth_view: wgpu::TextureView,
    }

    impl Target {
        fn new(device: &RenderDevice, format: wgpu::TextureFormat) -> Self {
            let size = wgpu::Extent3d {
                width: SIDE,
                height: SIDE,
                depth_or_array_layers: 1,
            };
            let texture = |label, format, usage| {
                device.device.create_texture(&wgpu::TextureDescriptor {
                    label: Some(label),
                    size,
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format,
                    usage: usage | wgpu::TextureUsages::RENDER_ATTACHMENT,
                    view_formats: &[],
                })
            };
            let color = texture("haze test color", format, wgpu::TextureUsages::COPY_SRC);
            let depth = texture(
                "haze test depth",
                wgpu::TextureFormat::Depth32Float,
                wgpu::TextureUsages::TEXTURE_BINDING,
            );
            Self {
                color_view: color.create_view(&wgpu::TextureViewDescriptor::default()),
                depth_view: depth.create_view(&wgpu::TextureViewDescriptor::default()),
            }
        }
    }

    /// Records the pass over `target` in a submission of its own, as a frame does, and returns
    /// the validation error it raised.
    fn record(device: &RenderDevice, pass: &mut LavaHazePass, target: &Target) -> Option<String> {
        let tracked = device.tracked();
        let queue = device.tracked_queue();
        let scope = device.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let mut encoder = device.device.create_command_encoder(&Default::default());
        encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("haze test depth clear"),
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: &target.depth_view,
                depth_ops: Some(wgpu::Operations {
                    load: wgpu::LoadOp::Clear(1.0),
                    store: wgpu::StoreOp::Store,
                }),
                stencil_ops: None,
            }),
            ..Default::default()
        });
        let mut ctx = FramePassContext::for_test(
            &tracked,
            &queue,
            &mut encoder,
            &target.color_view,
            &target.depth_view,
        );
        ctx.clip_from_world = camera();
        ctx.eye = EYE;
        pass.record(&mut ctx).expect("the pass records");
        queue.submit([encoder.finish()]);
        regia_core::tasks::block_on(scope.pop()).map(|err| err.to_string())
    }

    /// An app that lost its device starts the next session in the same process on a new device.
    /// The new device's frames must not use the first device's query set and buffers.
    #[test]
    fn a_second_device_times_the_pass_with_its_own_queries() {
        let _serial = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
        let (_turn, first) = crate::isolated_test_device();
        let second = crate::test_device();
        let timed = wgpu::Features::TIMESTAMP_QUERY | wgpu::Features::TIMESTAMP_QUERY_INSIDE_PASSES;
        if !first.device.features().contains(timed) {
            eprintln!("skipping: no timestamps inside passes on this adapter");
            return;
        }
        publish_axis_column();
        for device in [&first, &second, &first] {
            let target = Target::new(device, wgpu::TextureFormat::Rgba16Float);
            let error = record(device, &mut LavaHazePass::new(), &target);
            assert_eq!(error, None, "the pass is valid on every device");
            assert!(
                read_last_pass_ms(&device.device, &device.queue).is_some(),
                "the device that recorded last reads its time"
            );
        }
        publish(&[], 0.0, 0.0);
    }

    /// A frame's HDR target moves between the two formats with the quality and the temporal
    /// passes, and one renderer keeps its pass across the change.
    #[test]
    fn the_pass_follows_a_change_of_hdr_format() {
        let _serial = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
        let device = crate::test_device();
        publish_axis_column();
        let mut pass = LavaHazePass::new();
        let errors = [
            wgpu::TextureFormat::Rgba16Float,
            wgpu::TextureFormat::Rg11b10Ufloat,
            wgpu::TextureFormat::Rgba16Float,
        ]
        .map(|format| record(&device, &mut pass, &Target::new(&device, format)));
        publish(&[], 0.0, 0.0);
        assert_eq!(errors, [None, None, None]);
    }

    /// Only the device that recorded the last timed pass can complete its readback, so another
    /// device gets `None` at once instead of a wait that never ends.
    #[test]
    fn another_device_reads_no_pass_time_and_does_not_wait() {
        let _serial = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
        let (_turn, owner) = crate::isolated_test_device();
        let other = crate::test_device();
        publish_axis_column();
        let target = Target::new(&owner, wgpu::TextureFormat::Rgba16Float);
        let error = record(&owner, &mut LavaHazePass::new(), &target);
        publish(&[], 0.0, 0.0);
        assert_eq!(error, None);
        let (tx, rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let _ = tx.send(read_last_pass_ms(&other.device, &other.queue));
        });
        let answer = rx.recv_timeout(std::time::Duration::from_secs(20));
        if answer.is_err() {
            // The reader waits for the owner's map: complete it, so the thread ends.
            let _ = owner.device.poll(wgpu::PollType::wait_indefinitely());
        }
        reader.join().expect("the reader ends");
        assert_eq!(answer, Ok(None), "no pass was timed on this device");
    }

    #[test]
    fn zero_offset_field_fnv_is_pinned() {
        assert_eq!(fnv1a64(&[0u8; 64]), ZERO_OFFSET_FIELD_FNV);
    }

    #[test]
    fn hot_sample_offset_is_in_range() {
        let offset = distortion_offset([0.5, 0.25], 1.25, 1.0, 1.0);
        let length = offset[0].hypot(offset[1]);
        assert!((1.0..8.0).contains(&length), "offset {offset:?} length {length}");
        assert!(offset[0].abs() <= 8.0 && offset[1].abs() <= 8.0);
        let quiet = distortion_offset([0.5, 0.25], 1.25, 0.0, 1.0);
        assert_eq!(quiet, [0.0, 0.0]);
    }

    #[test]
    fn weight_is_zero_on_crust_and_near_hits() {
        let column = LavaHazeColumn {
            center_xz: [0.0, -8.0],
            surface_y: -1.0,
            radius_m: 3.0,
            height_m: 4.0,
            haze: 1.0,
        };
        let eye = [0.0, 0.0, 0.0];
        assert!(
            column_weight(eye, [0.0, 0.8, -20.0], &column) > 0.0,
            "a far hit through the slab"
        );
        assert_eq!(column_weight(eye, [0.0, -2.0, -2.0], &column), 0.0);
        assert_eq!(column_weight(eye, [0.0, -1.0, -8.0], &column), 0.0);
        assert!(
            column_weight([0.0, 2.0, -8.0], [0.0, -2.0, -8.0], &column) > 0.0,
            "ground under the pool, seen through the slab"
        );
    }

    #[test]
    fn presets_and_a_runtime_strength_keep_the_row() {
        assert_eq!(
            RenderProfile::from_preset(RenderProfilePreset::DesktopHigh).lava_heat_haze,
            1.0
        );
        assert_eq!(
            RenderProfile::from_preset(RenderProfilePreset::DesktopUltra).lava_heat_haze,
            1.0
        );
        assert_eq!(
            RenderProfile::from_preset(RenderProfilePreset::DesktopLow).lava_heat_haze,
            0.0
        );
        assert_eq!(
            RenderProfile::from_preset(RenderProfilePreset::MobileLow).lava_heat_haze,
            0.0
        );
        assert_eq!(
            RenderProfile::from_preset(RenderProfilePreset::MobileHigh).lava_heat_haze,
            0.0
        );
        assert_eq!(
            RenderProfile::from_preset(RenderProfilePreset::Deck).lava_heat_haze,
            0.0
        );
        let mut settings = RenderSettings::from_profile(RenderProfilePreset::DesktopHigh);
        settings.profile.lava_heat_haze = 0.5;
        assert_eq!(settings.preset(), Some(RenderProfilePreset::DesktopHigh));
        assert_eq!(crate::cinematic::cinematic_profile().lava_heat_haze, 1.0);
        assert_eq!(crate::quality::QualityTier::Medium.profile().lava_heat_haze, 1.0);
        assert_eq!(crate::quality::QualityTier::VeryLow.profile().lava_heat_haze, 0.0);
    }
}
