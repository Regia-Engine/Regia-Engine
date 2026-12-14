// SPDX-License-Identifier: MPL-2.0
//! The device plant test of foliage contact detection (spec 141 § 6.2,
//! `shaders/foliage_contact.wgsl`, ADR-12339). [`PusherGrid`] bins every pusher's swept bounding
//! sphere into a camera-centred 2D grid of [`PUSHER_GRID_CELL_M`] cells on the host.
//! [`FoliageContactGpu`] runs one invocation per plant: it scans the cells within the plant's
//! reach and keeps the pushers whose sphere reaches the plant, the same test as
//! [`PusherCull::near`](super::contact::PusherCull::near). It writes each plant's pusher count and
//! the [`MAX_NEAR_PUSHERS`] smallest indices. [`PusherGrid::near_capped`] is the CPU mirror.
//!
//! [`FoliageBoneContactGpu`] is the second half of the test (ADR-12365): for each plant's bones and
//! the pushers the plant test kept, the deepest penetration of the bone's contact points, under
//! the bone pass's current pose, into the pushers' capsules in the plant's object space.
//! [`mirror_bone_hits`] is its CPU mirror, the same test as the contact search of
//! [`modal_contact_force`](super::contact::modal_contact_force).
//!
//! [`FoliageContactForceGpu`] turns each bone's hit into the modal contact force of
//! [`modal_contact_force`](super::contact::modal_contact_force), with the momentum cap per pusher
//! the plant test kept, into the modal pass's per-bone contact forces (ADR-12391).
//! [`mirror_bone_forces`] is its CPU mirror.
//!
//! Original code (spec 141 § 6.2).

use regia_core::math::{Affine3A, Vec3};

use super::contact::{
    ContactTable, FoliagePusher, MAX_PUSHER_CAPSULES, MOMENTUM_DT_EFF_S, PUSHER_GRID_CELL_M, PusherCapsule,
    capsule_penetration, contact_point,
};
use super::gpu::{FoliageModalGpu, timestamp_interval_ms};
use super::runtime::{BoneXform, SpeciesTable, add3, dot3, scale3, sub3};
use crate::{RenderDevice, RenderError};

/// Grid cells per side of [`PusherGrid`] (2 m cells: 256 m, the near wind volume's width).
pub const PUSHER_GRID_DIM: usize = 128;

/// Pusher indices [`FoliageContactGpu`] writes per plant; [`NearPushers::total`] counts the rest.
pub const MAX_NEAR_PUSHERS: usize = 15;

/// The most pushers [`FoliageContactGpu`] takes.
pub const MAX_CONTACT_PUSHERS: usize = 1 << 16;

/// The most plants [`FoliageContactGpu`] and [`FoliageBoneContactGpu`] take (64 bytes per plant
/// in the largest buffer: 128 MiB, the default storage binding limit).
pub const MAX_CONTACT_PLANTS: usize = 1 << 21;

/// The most bones [`FoliageBoneContactGpu`] takes (32 bytes per bone in its output: 128 MiB).
pub const MAX_CONTACT_BONES: usize = 1 << 22;

/// `vec4` entries per bone in [`FoliageBoneContactGpu`]'s output.
const HIT_STRIDE_VEC4: usize = 2;

/// `u32` words per plant in the output: the count, then [`MAX_NEAR_PUSHERS`] indices.
const NEAR_STRIDE: usize = 16;

/// Invocations per dispatch row (65,535 workgroups of 64).
const ROW: u32 = 65_535 * 64;

/// The pushers near one plant.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NearPushers {
    /// How many pushers reach the plant.
    pub total: u32,
    /// The smallest `min(total, MAX_NEAR_PUSHERS)` of their indices, in increasing order.
    pub indices: Vec<u32>,
}

/// Pushers' swept bounding spheres binned into a camera-centred grid of
/// [`PUSHER_GRID_DIM`]² cells of [`PUSHER_GRID_CELL_M`]. A pusher outside the grid is binned in
/// the nearest edge cell, so a plant near the edge still finds it. A pusher with a non-finite
/// centre or radius is never near any plant.
#[derive(Clone, Debug)]
pub struct PusherGrid {
    pushers: Vec<[f32; 4]>,
    origin: [f32; 2],
    r_max: f32,
    lo: Vec3,
    hi: Vec3,
    starts: Vec<u32>,
    items: Vec<u32>,
}

fn cell_of(v: f32, origin: f32) -> usize {
    ((v - origin) / PUSHER_GRID_CELL_M)
        .floor()
        .clamp(0.0, (PUSHER_GRID_DIM - 1) as f32) as usize
}

impl PusherGrid {
    /// Bins `bounds` (each pusher's swept bounding sphere: centre, radius) around `camera`.
    pub fn new(camera: Vec3, bounds: &[(Vec3, f32)]) -> Self {
        let _span = tracing::trace_span!("foliage_dynamics::pusher_grid", pushers = bounds.len()).entered();
        let half = (PUSHER_GRID_DIM / 2) as f32 * PUSHER_GRID_CELL_M;
        let snap = |v: f32| {
            let s = (v / PUSHER_GRID_CELL_M).floor() * PUSHER_GRID_CELL_M - half;
            if s.is_finite() { s } else { -half }
        };
        let origin = [snap(camera.x), snap(camera.z)];
        let usable = |c: Vec3, r: f32| c.is_finite() && r.is_finite();
        let mut lo = Vec3::splat(f32::INFINITY);
        let mut hi = Vec3::splat(f32::NEG_INFINITY);
        let mut r_max = 0.0f32;
        for &(c, r) in bounds.iter().filter(|(c, r)| usable(*c, *r)) {
            lo = lo.min(c);
            hi = hi.max(c);
            r_max = r_max.max(r);
        }
        let cell = |c: Vec3| cell_of(c.z, origin[1]) * PUSHER_GRID_DIM + cell_of(c.x, origin[0]);
        let mut starts = vec![0u32; PUSHER_GRID_DIM * PUSHER_GRID_DIM + 1];
        for &(c, r) in bounds {
            if usable(c, r) {
                starts[cell(c) + 1] += 1;
            }
        }
        let mut acc = 0u32;
        for start in &mut starts {
            acc += *start;
            *start = acc;
        }
        let mut fill = starts.clone();
        let mut items = vec![0u32; acc as usize];
        for (i, &(c, r)) in bounds.iter().enumerate() {
            if usable(c, r) {
                let k = cell(c);
                items[fill[k] as usize] = i as u32;
                fill[k] += 1;
            }
        }
        Self {
            pushers: bounds.iter().map(|(c, r)| [c.x, c.y, c.z, *r]).collect(),
            origin,
            r_max,
            lo,
            hi,
            starts,
            items,
        }
    }

    /// The number of pushers, binned or not.
    pub fn len(&self) -> usize {
        self.pushers.len()
    }

    /// Whether there are no pushers.
    pub fn is_empty(&self) -> bool {
        self.pushers.is_empty()
    }

    /// The grid's lower corner in x and z, metres.
    pub fn origin(&self) -> [f32; 2] {
        self.origin
    }

    /// Fills `out` with the indices of the pushers whose sphere reaches a plant at `point` with
    /// reach `reach` (`|c − point|² ≤ (r + reach)²`), in increasing order. For finite inputs this
    /// is the set [`PusherCull::near`](super::contact::PusherCull::near) gives. A non-finite
    /// `point` or `reach` matches none.
    pub fn near(&self, point: Vec3, reach: f32, out: &mut Vec<u32>) {
        out.clear();
        self.scan(point, reach, |j| out.push(j));
        out.sort_unstable();
    }

    /// The CPU mirror of one plant's output of [`FoliageContactGpu`]: the count of
    /// [`Self::near`] and its first [`MAX_NEAR_PUSHERS`] indices.
    pub fn near_capped(&self, point: Vec3, reach: f32) -> NearPushers {
        let mut all = Vec::new();
        self.near(point, reach, &mut all);
        let total = all.len() as u32;
        all.truncate(MAX_NEAR_PUSHERS);
        NearPushers { total, indices: all }
    }

    fn scan(&self, point: Vec3, reach: f32, mut keep: impl FnMut(u32)) {
        if self.items.is_empty() || !point.is_finite() || !reach.is_finite() {
            return;
        }
        // A margin above the exact bound, so rounding never drops a pusher the exact test keeps.
        let m = (self.r_max + reach) * (1.0 + 1e-4) + 1e-3;
        if point.cmplt(self.lo - Vec3::splat(m)).any() || point.cmpgt(self.hi + Vec3::splat(m)).any() {
            return;
        }
        let (x0, x1) = (
            cell_of(point.x - m, self.origin[0]),
            cell_of(point.x + m, self.origin[0]),
        );
        let (z0, z1) = (
            cell_of(point.z - m, self.origin[1]),
            cell_of(point.z + m, self.origin[1]),
        );
        for iz in z0..=z1 {
            let row = iz * PUSHER_GRID_DIM;
            let (a, b) = (self.starts[row + x0] as usize, self.starts[row + x1 + 1] as usize);
            for &j in &self.items[a..b] {
                let [cx, cy, cz, r] = self.pushers[j as usize];
                let (dx, dy, dz) = (cx - point.x, cy - point.y, cz - point.z);
                let limit = r + reach;
                if dx * dx + dy * dy + dz * dz <= limit * limit {
                    keep(j);
                }
            }
        }
    }
}

/// Uniform of `foliage_contact.wgsl`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct ContactParams {
    counts: [u32; 4],
    grid: [f32; 4],
    lo: [f32; 4],
    hi: [f32; 4],
}

/// Rust and WGSL struct rows of the contact pass (`shader_contract`, ADR-3002).
pub(crate) fn contract_rows() -> Vec<crate::ContractRow> {
    vec![crate::contract_row!(
        "foliage_contact.wgsl",
        "Params",
        ContactParams { counts, grid, lo, hi }
    )]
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

fn entry(binding: u32, buffer: &wgpu::Buffer) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: buffer.as_entire_binding(),
    }
}

fn bytes_of(words: impl Iterator<Item = u32>) -> Vec<u8> {
    words.flat_map(u32::to_le_bytes).collect()
}

/// Refuses a buffer of `bytes` past the device's storage binding limit.
fn check_binding(device: &RenderDevice, what: &str, bytes: u64) -> Result<(), RenderError> {
    let limit = device.device.limits().max_storage_buffer_binding_size;
    if bytes > limit {
        return Err(RenderError::UploadTooLarge(format!(
            "{bytes} bytes of {what} for the foliage contact passes, the device binds at most {limit}"
        )));
    }
    Ok(())
}

fn uniform_entry() -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding: 0,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

fn read_words(
    device: &RenderDevice,
    buffer: &wgpu::Buffer,
    size: u64,
    label: &str,
) -> Result<Vec<u32>, RenderError> {
    let d = &device.device;
    let staging = d.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size,
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let mut encoder = d.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some(label) });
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
    let (words, _) = bytes.as_chunks::<4>();
    Ok(words.iter().map(|b| u32::from_le_bytes(*b)).collect())
}

/// One contact pass's GPU timestamps: the pass's begin and end, and the dispatches per pass.
struct PassStamps {
    set: wgpu::QuerySet,
    resolve: wgpu::Buffer,
    batch: u32,
}

impl PassStamps {
    /// The query set and resolve buffer, or `None` without `TIMESTAMP_QUERY`.
    fn new(device: &RenderDevice, label: &str, batch: u32) -> Option<Self> {
        if !device.device.features().contains(wgpu::Features::TIMESTAMP_QUERY) {
            return None;
        }
        let set = device.device.create_query_set(&wgpu::QuerySetDescriptor {
            label: Some(label),
            ty: wgpu::QueryType::Timestamp,
            count: 2,
        });
        let resolve = device.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size: 16,
            usage: wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        Some(Self {
            set,
            resolve,
            batch: batch.max(1),
        })
    }

    fn writes(&self) -> wgpu::ComputePassTimestampWrites<'_> {
        wgpu::ComputePassTimestampWrites {
            query_set: &self.set,
            beginning_of_pass_write_index: Some(0),
            end_of_pass_write_index: Some(1),
        }
    }

    fn resolve(&self, encoder: &mut wgpu::CommandEncoder) {
        encoder.resolve_query_set(&self.set, 0..2, &self.resolve, 0);
    }

    /// The last resolved pass's time per dispatch, ms; `None` when the pair is unresolved, equal
    /// or reversed, or the timestamp period is not positive.
    fn ms(&self, device: &RenderDevice) -> Result<Option<f64>, RenderError> {
        let w = read_words(device, &self.resolve, 16, "foliage contact stamps readback")?;
        if w.len() < 4 {
            return Ok(None);
        }
        let begin = u64::from(w[0]) | (u64::from(w[1]) << 32);
        let end = u64::from(w[2]) | (u64::from(w[3]) << 32);
        let period = f64::from(device.queue.get_timestamp_period());
        Ok(timestamp_interval_ms(begin, end, period, self.batch))
    }
}

/// Records one contact pass: `batch` dispatches of `groups` workgroups (64 invocations each, in
/// rows of [`ROW`] invocations), between the timestamps of `stamps` when set.
fn record_pass(
    encoder: &mut wgpu::CommandEncoder,
    label: &str,
    pipeline: &wgpu::ComputePipeline,
    group: &wgpu::BindGroup,
    groups: u32,
    stamps: Option<&PassStamps>,
) {
    {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some(label),
            timestamp_writes: stamps.map(PassStamps::writes),
        });
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, group, &[]);
        let x = groups.min(ROW / 64);
        let y = groups.div_ceil(x);
        for _ in 0..stamps.map_or(1, |s| s.batch) {
            pass.dispatch_workgroups(x, y, 1);
        }
    }
    if let Some(s) = stamps {
        s.resolve(encoder);
    }
}

/// The device plant test for up to a fixed number of plants and pushers.
pub struct FoliageContactGpu {
    pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
    params: wgpu::Buffer,
    pushers: wgpu::Buffer,
    starts: wgpu::Buffer,
    items: wgpu::Buffer,
    plants: wgpu::Buffer,
    near: wgpu::Buffer,
    plant_cap: usize,
    pusher_cap: usize,
    pusher_count: usize,
    uniform: ContactParams,
    stamps: Option<PassStamps>,
}

impl FoliageContactGpu {
    /// Builds the pass for up to `plants` plants and `pushers` pushers.
    ///
    /// # Errors
    ///
    /// [`RenderError::UploadTooLarge`] past [`MAX_CONTACT_PLANTS`], [`MAX_CONTACT_PUSHERS`] or
    /// the device's storage binding limit; a shader compose error.
    pub fn new(device: &RenderDevice, plants: usize, pushers: usize) -> Result<Self, RenderError> {
        let _span = tracing::info_span!("foliage_dynamics::contact_gpu_new", plants, pushers).entered();
        if plants > MAX_CONTACT_PLANTS || pushers > MAX_CONTACT_PUSHERS {
            return Err(RenderError::UploadTooLarge(format!(
                "{plants} plants and {pushers} pushers for the foliage contact pass, at most \
                 {MAX_CONTACT_PLANTS} and {MAX_CONTACT_PUSHERS}"
            )));
        }
        check_binding(device, "plant test output", (plants * NEAR_STRIDE * 4) as u64)?;
        let d = &device.device;
        let module = crate::lens::shader_module(
            &device.tracked(),
            "foliage contact",
            include_str!("../../shaders/foliage_contact.wgsl"),
            "foliage_contact.wgsl",
            &[],
        )?;
        let layout = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("foliage contact bgl"),
            entries: &[
                uniform_entry(),
                storage_entry(1, true),
                storage_entry(2, true),
                storage_entry(3, true),
                storage_entry(4, true),
                storage_entry(5, false),
            ],
        });
        let pl = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("foliage contact"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = d.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("foliage contact"),
            layout: Some(&pl),
            module: &module,
            entry_point: Some("plant_near"),
            compilation_options: Default::default(),
            cache: None,
        });
        let buffer = |label: &str, bytes: u64, usage: wgpu::BufferUsages| {
            d.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: bytes.max(16),
                usage: usage | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        };
        let storage = wgpu::BufferUsages::STORAGE;
        let cells = (PUSHER_GRID_DIM * PUSHER_GRID_DIM + 1) as u64;
        Ok(Self {
            pipeline,
            layout,
            params: buffer(
                "foliage contact params",
                size_of::<ContactParams>() as u64,
                wgpu::BufferUsages::UNIFORM,
            ),
            pushers: buffer("foliage contact pushers", pushers as u64 * 16, storage),
            starts: buffer("foliage contact cells", cells * 4, storage),
            items: buffer("foliage contact items", pushers as u64 * 4, storage),
            plants: buffer("foliage contact plants", plants as u64 * 16, storage),
            near: buffer(
                "foliage contact near",
                (plants * NEAR_STRIDE * 4) as u64,
                storage | wgpu::BufferUsages::COPY_SRC,
            ),
            plant_cap: plants,
            pusher_cap: pushers,
            pusher_count: 0,
            uniform: ContactParams {
                counts: [0, 0, ROW, PUSHER_GRID_DIM as u32],
                ..ContactParams::default()
            },
            stamps: None,
        })
    }

    /// Records GPU timestamps around the plant test from now on, when the device has `TIMESTAMP_QUERY`
    /// (returns whether it does). `batch` > 1 repeats the dispatch that many times inside the pass
    /// and [`FoliageContactGpu::pass_ms`] divides by it; the output is the same as one dispatch's.
    pub fn enable_timestamps(&mut self, device: &RenderDevice, batch: u32) -> bool {
        self.stamps = PassStamps::new(device, "foliage contact plant test stamps", batch);
        self.stamps.is_some()
    }

    /// The last recorded pass's GPU time per dispatch, ms; `None` without timestamps or when the
    /// pair is unresolved, equal or reversed, or the device reports a non-positive timestamp
    /// period.
    ///
    /// # Errors
    ///
    /// [`RenderError`] when the readback fails.
    pub fn pass_ms(&self, device: &RenderDevice) -> Result<Option<f64>, RenderError> {
        self.stamps.as_ref().map_or(Ok(None), |s| s.ms(device))
    }

    /// Uploads the plants: per plant its point (xyz) and reach (w), metres.
    ///
    /// # Errors
    ///
    /// [`RenderError::UploadTooLarge`] past the capacity given to [`Self::new`].
    pub fn set_plants(&mut self, device: &RenderDevice, plants: &[[f32; 4]]) -> Result<(), RenderError> {
        if plants.len() > self.plant_cap {
            return Err(RenderError::UploadTooLarge(format!(
                "{} plants for the foliage contact pass, built for {}",
                plants.len(),
                self.plant_cap
            )));
        }
        if !plants.is_empty() {
            let words = plants.iter().flatten().map(|x| x.to_bits());
            device.queue.write_buffer(&self.plants, 0, &bytes_of(words));
        }
        self.uniform.counts[0] = plants.len() as u32;
        Ok(())
    }

    /// Uploads a binned pusher set.
    ///
    /// # Errors
    ///
    /// [`RenderError::UploadTooLarge`] past the capacity given to [`Self::new`].
    pub fn set_pushers(&mut self, device: &RenderDevice, grid: &PusherGrid) -> Result<(), RenderError> {
        if grid.len() > self.pusher_cap {
            return Err(RenderError::UploadTooLarge(format!(
                "{} pushers for the foliage contact pass, built for {}",
                grid.len(),
                self.pusher_cap
            )));
        }
        let q = &device.queue;
        if !grid.pushers.is_empty() {
            q.write_buffer(
                &self.pushers,
                0,
                &bytes_of(grid.pushers.iter().flatten().map(|x| x.to_bits())),
            );
        }
        q.write_buffer(&self.starts, 0, &bytes_of(grid.starts.iter().copied()));
        if !grid.items.is_empty() {
            q.write_buffer(&self.items, 0, &bytes_of(grid.items.iter().copied()));
        }
        // An empty grid matches no plant: the shader reads the binned count.
        self.uniform.counts[1] = grid.items.len() as u32;
        self.pusher_count = grid.len();
        self.uniform.grid = [grid.origin[0], grid.origin[1], PUSHER_GRID_CELL_M, grid.r_max];
        self.uniform.lo = [grid.lo.x, grid.lo.y, grid.lo.z, 0.0];
        self.uniform.hi = [grid.hi.x, grid.hi.y, grid.hi.z, 0.0];
        Ok(())
    }

    /// Records the pass into `encoder` for the plants and pushers last uploaded.
    pub fn encode(&self, device: &RenderDevice, encoder: &mut wgpu::CommandEncoder) {
        let plants = self.uniform.counts[0];
        let _span = tracing::trace_span!("foliage_dynamics::contact_plant_near", plants).entered();
        if plants == 0 {
            return;
        }
        let u = self.uniform;
        let words = u
            .counts
            .into_iter()
            .chain(u.grid.into_iter().chain(u.lo).chain(u.hi).map(f32::to_bits));
        device.queue.write_buffer(&self.params, 0, &bytes_of(words));
        let group = device.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("foliage contact"),
            layout: &self.layout,
            entries: &[
                entry(0, &self.params),
                entry(1, &self.pushers),
                entry(2, &self.starts),
                entry(3, &self.items),
                entry(4, &self.plants),
                entry(5, &self.near),
            ],
        });
        record_pass(
            encoder,
            "foliage contact plant test",
            &self.pipeline,
            &group,
            plants.div_ceil(64),
            self.stamps.as_ref(),
        );
    }

    /// The output buffer: per plant 16 `u32` words, the count of pushers that reach it, then the
    /// [`MAX_NEAR_PUSHERS`] smallest indices in increasing order (unused slots hold `u32::MAX`).
    pub fn near_buffer(&self) -> &wgpu::Buffer {
        &self.near
    }

    /// Reads the output back for the plants last uploaded (tests and the agent).
    ///
    /// # Errors
    ///
    /// [`RenderError::Poll`] or [`RenderError::Readback`] when the readback fails.
    pub fn read_near(&self, device: &RenderDevice) -> Result<Vec<NearPushers>, RenderError> {
        let plants = self.uniform.counts[0] as usize;
        if plants == 0 {
            return Ok(Vec::new());
        }
        let size = (plants * NEAR_STRIDE * 4) as u64;
        let words = read_words(device, &self.near, size, "foliage contact readback")?;
        let (rows, _) = words.as_chunks::<NEAR_STRIDE>();
        Ok(rows
            .iter()
            .map(|row| {
                let total = row[0];
                let kept = (total as usize).min(MAX_NEAR_PUSHERS);
                NearPushers {
                    total,
                    indices: row[1..1 + kept].to_vec(),
                }
            })
            .collect())
    }
}

/// The deepest contact of one bone found by [`FoliageBoneContactGpu`] or [`mirror_bone_hits`],
/// plant object space.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct BoneHit {
    /// The pusher's index in the plant test's pusher list.
    pub pusher: u32,
    /// The penetration depth, metres (positive).
    pub depth: f32,
    /// The bone's contact point that penetrates deepest.
    pub point: [f32; 3],
    /// The unit normal from the pusher capsule's axis to the point.
    pub normal: [f32; 3],
}

/// One plant's record for [`FoliageBoneContactGpu`]: its world-to-object map, where its bones
/// start in the bone pass's output and its species.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ContactPlantFrame {
    /// Rows of the world-to-object affine map: the linear part in `xyz`, the translation in `w`.
    pub to_object: [[f32; 4]; 3],
    /// The plant's uniform scale (object to world): pusher radii are divided by it.
    pub scale: f32,
    /// The plant's first bone in the bone pass's output.
    pub bone_base: u32,
    /// The plant's species, an index into the tables given to [`FoliageBoneContactGpu::new`].
    pub species: u32,
}

impl ContactPlantFrame {
    /// The record of a plant with world-to-object map `to_object` and uniform scale `scale`.
    pub fn new(to_object: &Affine3A, scale: f32, bone_base: u32, species: u32) -> Self {
        let m = to_object.matrix3;
        let t = to_object.translation;
        let row = |r: usize| [m.x_axis[r], m.y_axis[r], m.z_axis[r], t[r]];
        Self {
            to_object: [row(0), row(1), row(2)],
            scale,
            bone_base,
            species,
        }
    }

    /// `p` in the plant's object space, in the shader's order of operations.
    pub fn point_to_object(&self, p: Vec3) -> Vec3 {
        let [a, b, c] = self
            .to_object
            .map(|r| r[0] * p.x + r[1] * p.y + r[2] * p.z + r[3]);
        Vec3::new(a, b, c)
    }

    /// A world-space pusher capsule in the plant's object space, as the shader maps it.
    pub fn capsule_to_object(&self, c: &PusherCapsule) -> PusherCapsule {
        PusherCapsule::new(
            self.point_to_object(c.a),
            self.point_to_object(c.b),
            c.radius / self.scale,
        )
    }
}

/// The flattened contact tables of every species (`contact_tables` in
/// `shaders/foliage_contact.wgsl`): per species `[bones, first bone entry, 0, 0]`, then per bone
/// `[tip − rest pivot (f32 bits), capsule radius (f32 bits)]` and `[contact points, 0, 0, 0]`.
pub fn pack_contact_tables(species: &[(&SpeciesTable, &ContactTable)]) -> Vec<[u32; 4]> {
    let mut out = vec![[0u32; 4]; species.len()];
    for (s, (sp, table)) in species.iter().enumerate() {
        let first = out.len() as u32;
        let bones = sp
            .bones
            .min(sp.tips.len())
            .min(sp.rest_pivot.len())
            .min(table.points.len())
            .min(table.capsule_radius.len());
        for b in 0..bones {
            let seg = sub3(sp.tips[b], sp.rest_pivot[b]);
            out.push([
                seg[0].to_bits(),
                seg[1].to_bits(),
                seg[2].to_bits(),
                table.capsule_radius[b].to_bits(),
            ]);
            out.push([u32::from(table.points[b]), 0, 0, 0]);
        }
        out[s] = [bones as u32, first, 0, 0];
    }
    if out.is_empty() {
        out.push([0; 4]);
    }
    out
}

/// The CPU mirror of one plant's output of [`FoliageBoneContactGpu`]: per bone of `sp` the
/// deepest positive penetration of its contact points under `pose` into the capsules of
/// `pushers` (`(index, capsules in the plant's object space)`, at most [`MAX_PUSHER_CAPSULES`]
/// each), the first in (pusher, point, capsule) order on a tie. For one pusher this is the contact
/// [`modal_contact_force`](super::contact::modal_contact_force) finds on each bone.
pub fn mirror_bone_hits(
    sp: &SpeciesTable,
    table: &ContactTable,
    pose: &[BoneXform],
    pushers: &[(u32, &[PusherCapsule])],
) -> Vec<Option<BoneHit>> {
    let shaped = sp.bones.min(sp.tips.len()).min(sp.rest_pivot.len());
    (0..sp.bones)
        .map(|b| {
            let (Some(xf), Some(&n), Some(&r)) =
                (pose.get(b), table.points.get(b), table.capsule_radius.get(b))
            else {
                return None;
            };
            if b >= shaped {
                return None;
            }
            let mut best: Option<BoneHit> = None;
            for &(pusher, caps) in pushers {
                let caps = &caps[..caps.len().min(MAX_PUSHER_CAPSULES)];
                for i in 1..=n {
                    let point = contact_point(sp, xf, b, i, n);
                    for c in caps {
                        let (depth, normal) = capsule_penetration(point, r, c);
                        if depth > best.map_or(0.0, |h| h.depth) {
                            best = Some(BoneHit {
                                pusher,
                                depth,
                                point,
                                normal,
                            });
                        }
                    }
                }
            }
            best
        })
        .collect()
}

/// The device bone capsule test (spec 141 § 6.2, ADR-12365): one invocation per bone of the plants
/// of a [`FoliageContactGpu`] run, over the pushers that pass kept for the bone's plant and the
/// bone pass's current pose. Each of the plants' bones gets its [`BoneHit`] or none.
pub struct FoliageBoneContactGpu {
    pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
    frames: wgpu::Buffer,
    caps: wgpu::Buffer,
    tables: wgpu::Buffer,
    hits: wgpu::Buffer,
    /// Per bone, the index of the plant whose bone it is (`u32::MAX` for none).
    bone_plant: wgpu::Buffer,
    /// Each plant's (bone base, species) when `bone_plant` was last written.
    plant_layout: Vec<[u32; 2]>,
    species_bones: Vec<u32>,
    plant_cap: usize,
    bone_cap: usize,
    pusher_cap: usize,
    plant_count: usize,
    pusher_count: usize,
    bones_used: u32,
    stamps: Option<PassStamps>,
}

impl FoliageBoneContactGpu {
    /// Builds the pass for up to `plants` plants, `bones` bones in the bone pass's output and
    /// `pushers` pushers, over the contact tables of `species`.
    ///
    /// # Errors
    ///
    /// [`RenderError::UploadTooLarge`] past [`MAX_CONTACT_PLANTS`], [`MAX_CONTACT_BONES`],
    /// [`MAX_CONTACT_PUSHERS`] or the device's storage binding limit; a shader compose error.
    pub fn new(
        device: &RenderDevice,
        plants: usize,
        bones: usize,
        pushers: usize,
        species: &[(&SpeciesTable, &ContactTable)],
    ) -> Result<Self, RenderError> {
        let _span =
            tracing::info_span!("foliage_dynamics::bone_contact_gpu_new", plants, bones, pushers).entered();
        if plants > MAX_CONTACT_PLANTS || bones > MAX_CONTACT_BONES || pushers > MAX_CONTACT_PUSHERS {
            return Err(RenderError::UploadTooLarge(format!(
                "{plants} plants, {bones} bones and {pushers} pushers for the foliage bone contact pass, at \
                 most {MAX_CONTACT_PLANTS}, {MAX_CONTACT_BONES} and {MAX_CONTACT_PUSHERS}"
            )));
        }
        let table_words = pack_contact_tables(species);
        let cap_entries = pushers * (1 + 2 * MAX_PUSHER_CAPSULES);
        check_binding(device, "plant frames", (plants * 64) as u64)?;
        check_binding(device, "bone hits", (bones * HIT_STRIDE_VEC4 * 16) as u64)?;
        check_binding(device, "bone plants", (bones * 4) as u64)?;
        check_binding(device, "contact tables", (table_words.len() * 16) as u64)?;
        let d = &device.device;
        let module = crate::lens::shader_module(
            &device.tracked(),
            "foliage bone contact",
            include_str!("../../shaders/foliage_contact.wgsl"),
            "foliage_contact.wgsl",
            &[],
        )?;
        let layout = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("foliage bone contact bgl"),
            entries: &[
                uniform_entry(),
                storage_entry(5, false),
                storage_entry(6, true),
                storage_entry(7, true),
                storage_entry(8, true),
                storage_entry(9, true),
                storage_entry(10, false),
                storage_entry(15, true),
            ],
        });
        let pl = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("foliage bone contact"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = d.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("foliage bone contact"),
            layout: Some(&pl),
            module: &module,
            entry_point: Some("bone_contact"),
            compilation_options: Default::default(),
            cache: None,
        });
        let buffer = |label: &str, bytes: u64, usage: wgpu::BufferUsages| {
            d.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: bytes.max(16),
                usage: usage | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        };
        let storage = wgpu::BufferUsages::STORAGE;
        let tables = buffer("foliage contact tables", (table_words.len() * 16) as u64, storage);
        device
            .queue
            .write_buffer(&tables, 0, &bytes_of(table_words.iter().flatten().copied()));
        let species_bones = table_words.iter().take(species.len()).map(|h| h[0]).collect();
        Ok(Self {
            pipeline,
            layout,
            frames: buffer("foliage contact frames", (plants * 64) as u64, storage),
            caps: buffer("foliage contact capsules", (cap_entries * 16) as u64, storage),
            tables,
            hits: buffer(
                "foliage contact hits",
                (bones * HIT_STRIDE_VEC4 * 16) as u64,
                storage | wgpu::BufferUsages::COPY_SRC,
            ),
            bone_plant: buffer("foliage contact bone plants", (bones * 4) as u64, storage),
            plant_layout: Vec::new(),
            species_bones,
            plant_cap: plants,
            bone_cap: bones,
            pusher_cap: pushers,
            plant_count: 0,
            pusher_count: 0,
            bones_used: 0,
            stamps: None,
        })
    }

    /// Records GPU timestamps around the bone test from now on, when the device has `TIMESTAMP_QUERY`
    /// (returns whether it does). `batch` > 1 repeats the dispatch that many times inside the pass
    /// and [`FoliageBoneContactGpu::pass_ms`] divides by it; the output is the same as one dispatch's.
    pub fn enable_timestamps(&mut self, device: &RenderDevice, batch: u32) -> bool {
        self.stamps = PassStamps::new(device, "foliage contact bone test stamps", batch);
        self.stamps.is_some()
    }

    /// The last recorded pass's GPU time per dispatch, ms; `None` without timestamps or when the
    /// pair is unresolved, equal or reversed, or the device reports a non-positive timestamp
    /// period.
    ///
    /// # Errors
    ///
    /// [`RenderError`] when the readback fails.
    pub fn pass_ms(&self, device: &RenderDevice) -> Result<Option<f64>, RenderError> {
        self.stamps.as_ref().map_or(Ok(None), |s| s.ms(device))
    }

    /// Uploads the plants' records, in the order of the plant test's plants.
    /// If bone ranges overlap, the last plant owns their shared bones.
    ///
    /// # Errors
    ///
    /// [`RenderError::UploadTooLarge`] past the plant capacity, for a species past the tables
    /// given to [`Self::new`], or for bones past the bone capacity.
    pub fn set_frames(
        &mut self,
        device: &RenderDevice,
        frames: &[ContactPlantFrame],
    ) -> Result<(), RenderError> {
        if frames.len() > self.plant_cap {
            return Err(RenderError::UploadTooLarge(format!(
                "{} plants for the foliage bone contact pass, built for {}",
                frames.len(),
                self.plant_cap
            )));
        }
        let mut used = 0u64;
        for (i, f) in frames.iter().enumerate() {
            let Some(&nb) = self.species_bones.get(f.species as usize) else {
                return Err(RenderError::UploadTooLarge(format!(
                    "plant {i} has species {} for the foliage bone contact pass, which has {} species",
                    f.species,
                    self.species_bones.len()
                )));
            };
            used = used.max(u64::from(f.bone_base) + u64::from(nb));
        }
        if used > self.bone_cap as u64 {
            return Err(RenderError::UploadTooLarge(format!(
                "bones up to {used} for the foliage bone contact pass, built for {}",
                self.bone_cap
            )));
        }
        if !frames.is_empty() {
            let words = frames.iter().flat_map(|f| {
                let [r0, r1, r2] = f.to_object.map(|r| r.map(f32::to_bits));
                [r0, r1, r2, [f.bone_base, f.species, f.scale.to_bits(), 0]]
                    .into_iter()
                    .flatten()
            });
            device.queue.write_buffer(&self.frames, 0, &bytes_of(words));
        }
        let _span = tracing::trace_span!(
            "foliage_dynamics::contact_bone_layout",
            plants = frames.len(),
            bones = used
        )
        .entered();
        let layout: Vec<[u32; 2]> = frames.iter().map(|f| [f.bone_base, f.species]).collect();
        if layout != self.plant_layout {
            // Bones of no plant read `u32::MAX` and keep their hits; where plants share a bone, the
            // later plant owns it.
            let mut owner = vec![u32::MAX; used as usize];
            for (i, f) in frames.iter().enumerate() {
                let nb = self.species_bones[f.species as usize] as usize;
                let base = f.bone_base as usize;
                owner[base..base + nb].fill(i as u32);
            }
            if !owner.is_empty() {
                device
                    .queue
                    .write_buffer(&self.bone_plant, 0, &bytes_of(owner.into_iter()));
            }
            self.plant_layout = layout;
        }
        self.plant_count = frames.len();
        self.bones_used = used as u32;
        Ok(())
    }

    /// Uploads every pusher's capsules, world space, in the order of the plant test's pushers (the
    /// first [`MAX_PUSHER_CAPSULES`] of each are kept).
    ///
    /// # Errors
    ///
    /// [`RenderError::UploadTooLarge`] past the pusher capacity.
    pub fn set_capsules(
        &mut self,
        device: &RenderDevice,
        pushers: &[&[PusherCapsule]],
    ) -> Result<(), RenderError> {
        if pushers.len() > self.pusher_cap {
            return Err(RenderError::UploadTooLarge(format!(
                "{} pushers for the foliage bone contact pass, built for {}",
                pushers.len(),
                self.pusher_cap
            )));
        }
        let mut ranges = Vec::with_capacity(pushers.len());
        let mut body: Vec<[u32; 4]> = Vec::new();
        for caps in pushers {
            let caps = &caps[..caps.len().min(MAX_PUSHER_CAPSULES)];
            ranges.push([(pushers.len() + body.len()) as u32, caps.len() as u32, 0, 0]);
            for c in caps {
                body.push([c.a.x, c.a.y, c.a.z, c.radius].map(f32::to_bits));
                body.push([c.b.x, c.b.y, c.b.z, 0.0].map(f32::to_bits));
            }
        }
        if !ranges.is_empty() {
            let words = ranges.iter().chain(&body).flatten().copied();
            device.queue.write_buffer(&self.caps, 0, &bytes_of(words));
        }
        self.pusher_count = pushers.len();
        Ok(())
    }

    /// Records the pass into `encoder` after `plant_test`'s, over the bone pass's output `bones`
    /// ([`FoliageModalGpu::bones_buffer`](super::gpu::FoliageModalGpu::bones_buffer)).
    ///
    /// # Errors
    ///
    /// [`RenderError::Encode`] when the frames or capsules last uploaded do not match the plant
    /// test's plants and pushers, or `bones` is smaller than the frames' bones.
    pub fn encode(
        &self,
        device: &RenderDevice,
        encoder: &mut wgpu::CommandEncoder,
        plant_test: &FoliageContactGpu,
        bones: &wgpu::Buffer,
    ) -> Result<(), RenderError> {
        let plants = plant_test.uniform.counts[0];
        let _span = tracing::trace_span!("foliage_dynamics::contact_bone_test", plants).entered();
        if plants as usize != self.plant_count || plant_test.pusher_count != self.pusher_count {
            return Err(RenderError::Encode(format!(
                "foliage bone contact: {} frames and {} capsule sets for a plant test of {plants} plants and {} \
                 pushers",
                self.plant_count, self.pusher_count, plant_test.pusher_count
            )));
        }
        if bones.size() < u64::from(self.bones_used) * 64 {
            return Err(RenderError::Encode(format!(
                "foliage bone contact: a bone buffer of {} bytes for {} bones",
                bones.size(),
                self.bones_used
            )));
        }
        if plants == 0 || self.bones_used == 0 {
            return Ok(());
        }
        let group = device.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("foliage bone contact"),
            layout: &self.layout,
            entries: &[
                entry(0, &plant_test.params),
                entry(5, &plant_test.near),
                entry(6, &self.frames),
                entry(7, &self.caps),
                entry(8, &self.tables),
                entry(9, bones),
                entry(10, &self.hits),
                // Bound at the bones in use: the shader takes its invocation count from the length.
                wgpu::BindGroupEntry {
                    binding: 15,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: &self.bone_plant,
                        offset: 0,
                        size: std::num::NonZeroU64::new(u64::from(self.bones_used) * 4),
                    }),
                },
            ],
        });
        record_pass(
            encoder,
            "foliage contact bone test",
            &self.pipeline,
            &group,
            self.bones_used.div_ceil(64),
            self.stamps.as_ref(),
        );
        Ok(())
    }

    /// The output buffer: per bone (bone base + bone) two `vec4`, `[point xyz, depth]` and
    /// `[normal xyz, pusher index (u32 bits)]`, plant object space; depth 0 and pusher `u32::MAX`
    /// when no point penetrates. Bones no plant covers keep their old contents.
    pub fn hits_buffer(&self) -> &wgpu::Buffer {
        &self.hits
    }

    /// Reads the output back for bones `0..` the highest bone the last frames cover (tests and the
    /// agent).
    ///
    /// # Errors
    ///
    /// [`RenderError::Poll`] or [`RenderError::Readback`] when the readback fails.
    pub fn read_hits(&self, device: &RenderDevice) -> Result<Vec<Option<BoneHit>>, RenderError> {
        if self.bones_used == 0 {
            return Ok(Vec::new());
        }
        let size = u64::from(self.bones_used) * (HIT_STRIDE_VEC4 * 16) as u64;
        let words = read_words(device, &self.hits, size, "foliage bone contact readback")?;
        let (rows, _) = words.as_chunks::<8>();
        Ok(rows
            .iter()
            .map(|w| {
                let f = |k: usize| f32::from_bits(w[k]);
                (w[7] != u32::MAX).then(|| BoneHit {
                    pusher: w[7],
                    depth: f(3),
                    point: [f(0), f(1), f(2)],
                    normal: [f(4), f(5), f(6)],
                })
            })
            .collect())
    }
}

/// One pusher's motion for [`FoliageContactForceGpu`] and [`mirror_bone_forces`], world space.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PusherMotion {
    /// Linear velocity, m/s.
    pub velocity: Vec3,
    /// Mass, kg (negative counts as 0).
    pub mass_kg: f32,
    /// Contact strength scale (negative counts as 0).
    pub strength: f32,
}

impl PusherMotion {
    /// The motion of `p`; a non-finite strength counts as 1, as on the CPU path.
    pub fn of(p: &FoliagePusher) -> Self {
        Self {
            velocity: p.velocity,
            mass_kg: p.mass_kg,
            strength: if p.strength.is_finite() { p.strength } else { 1.0 },
        }
    }
}

/// The modal contact force tables of every species (`force_tables` in
/// `shaders/foliage_contact.wgsl`): per species `[modes, bones, first shape entry, ω_c (f32
/// bits)]` with `ω_c = π / (2 dt)`, then the tip shapes `[d xyz (f32 bits), 0]` of mode `k` and
/// bone `b` at `first + k * bones + b`.
pub fn pack_force_tables(species: &[&SpeciesTable]) -> Vec<[u32; 4]> {
    let mut out = vec![[0u32; 4]; species.len()];
    for (s, sp) in species.iter().enumerate() {
        let first = out.len() as u32;
        let modes = shape_modes(sp);
        out.extend(
            sp.displacement_shapes[..modes * sp.bones]
                .iter()
                .map(|d| [d[0].to_bits(), d[1].to_bits(), d[2].to_bits(), 0]),
        );
        out[s] = [modes as u32, sp.bones as u32, first, contact_omega(sp).to_bits()];
    }
    if out.is_empty() {
        out.push([0; 4]);
    }
    out
}

/// The modes with a full set of tip shapes: `modes`, at most the shape count over `bones`.
fn shape_modes(sp: &SpeciesTable) -> usize {
    sp.displacement_shapes
        .len()
        .checked_div(sp.bones)
        .map_or(0, |m| sp.modes.min(m))
}

/// The contact frequency `π / (2 dt)` of [`modal_contact_force`](super::contact::modal_contact_force).
fn contact_omega(sp: &SpeciesTable) -> f32 {
    std::f32::consts::PI / (2.0 * sp.dt.max(1e-6))
}

/// `v` mapped by the linear part of `frame`'s world-to-object map in the shader's order of
/// operations; zero when not finite.
fn object_velocity(frame: &ContactPlantFrame, v: Vec3) -> [f32; 3] {
    let o = frame.to_object.map(|r| r[0] * v.x + r[1] * v.y + r[2] * v.z);
    if o.iter().all(|c| c.is_finite()) {
        o
    } else {
        [0.0; 3]
    }
}

/// The CPU mirror of one plant's output of [`FoliageContactForceGpu`] (ADR-12391): per bone of
/// `hits` (the plant's [`BoneHit`]s, bone order) the force of
/// [`modal_contact_force`](super::contact::modal_contact_force) at the bone's hit, with `qd[k]`
/// the plant's current modal rates and `pushers[j]` the motion of pusher `j`. The momentum cap
/// then applies once per pusher of `near` (the plant test's kept indices) over the bones whose hit
/// names it. For one pusher this is [`modal_contact_force`](super::contact::modal_contact_force)'s
/// result; with several, each bone pushes only on its deepest pusher's account.
pub fn mirror_bone_forces(
    sp: &SpeciesTable,
    frame: &ContactPlantFrame,
    hits: &[Option<BoneHit>],
    qd: &[f32],
    near: &[u32],
    pushers: &[PusherMotion],
) -> Vec<[f32; 3]> {
    let modes = shape_modes(sp);
    let omega = contact_omega(sp);
    let mut out: Vec<[f32; 3]> = hits
        .iter()
        .enumerate()
        .map(|(b, hit)| {
            let Some(h) = hit else {
                return [0.0; 3];
            };
            if b >= sp.bones {
                return [0.0; 3];
            }
            let Some(p) = pushers.get(h.pusher as usize) else {
                return [0.0; 3];
            };
            let mut mobility = 0.0f32;
            let mut vb = [0.0f32; 3];
            for k in 0..modes {
                let d = sp.displacement_shapes[k * sp.bones + b];
                let dn = dot3(d, h.normal);
                mobility += dn * dn;
                vb = add3(vb, scale3(d, qd.get(k).copied().unwrap_or(0.0)));
            }
            if mobility <= 1e-12 {
                return [0.0; 3];
            }
            let m_eff = 1.0 / mobility;
            let k_c = m_eff * omega * omega;
            let c_c = 2.0 * m_eff * omega;
            let v = object_velocity(frame, p.velocity);
            let vrel = dot3(sub3(v, vb), h.normal);
            let mag = (k_c * h.depth + c_c * vrel.max(0.0)) * p.strength.max(0.0);
            scale3(h.normal, mag)
        })
        .collect();
    for &j in near.iter().take(MAX_NEAR_PUSHERS) {
        let Some(p) = pushers.get(j as usize) else {
            continue;
        };
        let mine = |h: &Option<BoneHit>| h.is_some_and(|h| h.pusher == j);
        let total = hits
            .iter()
            .zip(&out)
            .filter(|(h, _)| mine(h))
            .fold([0.0f32; 3], |t, (_, f)| add3(t, *f));
        let v = object_velocity(frame, p.velocity);
        let cap = p.mass_kg.max(0.0) * dot3(v, v).sqrt() / MOMENTUM_DT_EFF_S;
        let m = dot3(total, total).sqrt();
        if m > cap && m > 0.0 {
            let s = cap / m;
            for (h, f) in hits.iter().zip(out.iter_mut()) {
                if mine(h) {
                    *f = scale3(*f, s);
                }
            }
        }
    }
    out
}

/// The device modal contact force (spec 141 § 6.3 item 1, ADR-12391): one invocation per plant of
/// a [`FoliageBoneContactGpu`] run turns each bone's [`BoneHit`] into the force of
/// [`modal_contact_force`](super::contact::modal_contact_force), with the momentum cap per kept
/// pusher, and writes it into the modal pass's per-bone contact forces
/// ([`FoliageModalGpu::contact_forces_buffer`](super::gpu::FoliageModalGpu::contact_forces_buffer)),
/// which the modal step adds on the next frame's first tick. [`mirror_bone_forces`] is the CPU
/// mirror.
pub struct FoliageContactForceGpu {
    pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
    tables: wgpu::Buffer,
    rows: wgpu::Buffer,
    species: usize,
    pusher_cap: usize,
    pusher_count: usize,
    stamps: Option<PassStamps>,
}

impl FoliageContactForceGpu {
    /// Builds the pass for up to `pushers` pushers over the modal tables of `species`, in the
    /// order of the species of [`FoliageBoneContactGpu::new`].
    ///
    /// # Errors
    ///
    /// [`RenderError::UploadTooLarge`] past [`MAX_CONTACT_PUSHERS`] or the device's storage
    /// binding limit; a shader compose error.
    pub fn new(
        device: &RenderDevice,
        pushers: usize,
        species: &[&SpeciesTable],
    ) -> Result<Self, RenderError> {
        let _span = tracing::info_span!("foliage_dynamics::contact_force_gpu_new", pushers).entered();
        if pushers > MAX_CONTACT_PUSHERS {
            return Err(RenderError::UploadTooLarge(format!(
                "{pushers} pushers for the foliage contact force pass, at most {MAX_CONTACT_PUSHERS}"
            )));
        }
        let table_words = pack_force_tables(species);
        check_binding(device, "contact force tables", (table_words.len() * 16) as u64)?;
        let d = &device.device;
        let module = crate::lens::shader_module(
            &device.tracked(),
            "foliage contact force",
            include_str!("../../shaders/foliage_contact.wgsl"),
            "foliage_contact.wgsl",
            &[],
        )?;
        let layout = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("foliage contact force bgl"),
            entries: &[
                uniform_entry(),
                storage_entry(5, false),
                storage_entry(6, true),
                storage_entry(8, true),
                storage_entry(10, false),
                storage_entry(11, true),
                storage_entry(12, true),
                storage_entry(13, true),
                storage_entry(14, false),
            ],
        });
        let pl = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("foliage contact force"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = d.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("foliage contact force"),
            layout: Some(&pl),
            module: &module,
            entry_point: Some("contact_force"),
            compilation_options: Default::default(),
            cache: None,
        });
        let buffer = |label: &str, bytes: u64| {
            d.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: bytes.max(16),
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        };
        let tables = buffer("foliage contact force tables", (table_words.len() * 16) as u64);
        device
            .queue
            .write_buffer(&tables, 0, &bytes_of(table_words.iter().flatten().copied()));
        Ok(Self {
            pipeline,
            layout,
            tables,
            rows: buffer("foliage contact pusher motion", (pushers * 32) as u64),
            species: species.len(),
            pusher_cap: pushers,
            pusher_count: 0,
            stamps: None,
        })
    }

    /// Records GPU timestamps around the force pass from now on, when the device has `TIMESTAMP_QUERY`
    /// (returns whether it does). `batch` > 1 repeats the dispatch that many times inside the pass
    /// and [`FoliageContactForceGpu::pass_ms`] divides by it; the output is the same as one dispatch's.
    pub fn enable_timestamps(&mut self, device: &RenderDevice, batch: u32) -> bool {
        self.stamps = PassStamps::new(device, "foliage contact force stamps", batch);
        self.stamps.is_some()
    }

    /// The last recorded pass's GPU time per dispatch, ms; `None` without timestamps or when the
    /// pair is unresolved, equal or reversed, or the device reports a non-positive timestamp
    /// period.
    ///
    /// # Errors
    ///
    /// [`RenderError`] when the readback fails.
    pub fn pass_ms(&self, device: &RenderDevice) -> Result<Option<f64>, RenderError> {
        self.stamps.as_ref().map_or(Ok(None), |s| s.ms(device))
    }

    /// Uploads every pusher's motion, in the order of the plant test's pushers.
    ///
    /// # Errors
    ///
    /// [`RenderError::UploadTooLarge`] past the pusher capacity.
    pub fn set_pushers(
        &mut self,
        device: &RenderDevice,
        pushers: &[PusherMotion],
    ) -> Result<(), RenderError> {
        if pushers.len() > self.pusher_cap {
            return Err(RenderError::UploadTooLarge(format!(
                "{} pushers for the foliage contact force pass, built for {}",
                pushers.len(),
                self.pusher_cap
            )));
        }
        if !pushers.is_empty() {
            // `f32::max` maps NaN to 0, as `mirror_bone_forces` does; WGSL `max` leaves NaN to the
            // implementation, so the clamp happens here.
            let words = pushers.iter().flat_map(|p| {
                [
                    p.velocity.x,
                    p.velocity.y,
                    p.velocity.z,
                    p.mass_kg.max(0.0),
                    p.strength.max(0.0),
                    0.0,
                    0.0,
                    0.0,
                ]
                .map(f32::to_bits)
            });
            device.queue.write_buffer(&self.rows, 0, &bytes_of(words));
        }
        self.pusher_count = pushers.len();
        Ok(())
    }

    /// Records the pass into `encoder` after `bone_test`'s (itself after `plant_test`'s), over
    /// `modal`'s current state, writes `modal`'s per-bone contact forces and has its next frame
    /// add them. The plant test's plant `i` is `modal`'s plant `i`.
    ///
    /// # Errors
    ///
    /// [`RenderError::Encode`] when the plant counts of the three passes differ, the pusher
    /// motions last uploaded do not match the plant test's pushers, the bone test was built over
    /// a different number of species, or its frames reach past `modal`'s bones.
    pub fn encode(
        &self,
        device: &RenderDevice,
        encoder: &mut wgpu::CommandEncoder,
        plant_test: &FoliageContactGpu,
        bone_test: &FoliageBoneContactGpu,
        modal: &mut FoliageModalGpu,
    ) -> Result<(), RenderError> {
        let plants = plant_test.uniform.counts[0];
        let _span = tracing::trace_span!("foliage_dynamics::contact_force", plants).entered();
        if plants as usize != bone_test.plant_count || plants != modal.plants() {
            return Err(RenderError::Encode(format!(
                "foliage contact force: a plant test of {plants} plants, {} bone test frames and a modal bank of \
                 {} plants",
                bone_test.plant_count,
                modal.plants()
            )));
        }
        if plant_test.pusher_count != self.pusher_count || bone_test.species_bones.len() != self.species {
            return Err(RenderError::Encode(format!(
                "foliage contact force: {} pusher motions for {} pushers, {} species for a bone test of {}",
                self.pusher_count,
                plant_test.pusher_count,
                self.species,
                bone_test.species_bones.len()
            )));
        }
        if bone_test.bones_used > modal.total_bones() {
            return Err(RenderError::Encode(format!(
                "foliage contact force: frames reach bone {} of a modal bank of {} bones",
                bone_test.bones_used,
                modal.total_bones()
            )));
        }
        if plants == 0 {
            return Ok(());
        }
        let group = device.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("foliage contact force"),
            layout: &self.layout,
            entries: &[
                entry(0, &plant_test.params),
                entry(5, &plant_test.near),
                entry(6, &bone_test.frames),
                entry(8, &bone_test.tables),
                entry(10, &bone_test.hits),
                entry(11, &self.rows),
                entry(12, &self.tables),
                entry(13, modal.state_buffer()),
                entry(14, modal.contact_forces_buffer()),
            ],
        });
        record_pass(
            encoder,
            "foliage contact force",
            &self.pipeline,
            &group,
            plants.div_ceil(64),
            self.stamps.as_ref(),
        );
        modal.arm_contact_forces();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::foliage_dynamics::contact::PusherCull;

    /// A small deterministic generator (xorshift32) for the fixtures.
    struct Rng(u32);
    impl Rng {
        fn unit(&mut self) -> f32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 17;
            self.0 ^= self.0 << 5;
            (self.0 >> 8) as f32 / (1u32 << 24) as f32
        }
        fn range(&mut self, a: f32, b: f32) -> f32 {
            a + (b - a) * self.unit()
        }
    }

    fn brute(bounds: &[(Vec3, f32)], point: Vec3, reach: f32) -> Vec<u32> {
        bounds
            .iter()
            .enumerate()
            .filter(|(_, (c, r))| {
                let d = *c - point;
                let limit = r + reach;
                d.x * d.x + d.y * d.y + d.z * d.z <= limit * limit
            })
            .map(|(i, _)| i as u32)
            .collect()
    }

    #[test]
    fn grid_near_matches_pusher_cull_and_brute_force() {
        let mut rng = Rng(0x9e37_79b9);
        let camera = Vec3::new(37.3, 2.0, -81.6);
        // Clustered pushers, pushers spread past the grid's edges, one pusher, none.
        for (count, spread) in [(64usize, 20.0f32), (200, 400.0), (1, 5.0), (0, 1.0)] {
            let bounds: Vec<(Vec3, f32)> = (0..count)
                .map(|_| {
                    let c = camera
                        + Vec3::new(
                            rng.range(-spread, spread),
                            rng.range(-1.0, 3.0),
                            rng.range(-spread, spread),
                        );
                    (c, rng.range(0.2, 3.0))
                })
                .collect();
            let grid = PusherGrid::new(camera, &bounds);
            let cull = PusherCull::new(&bounds);
            let (mut a, mut b) = (Vec::new(), Vec::new());
            for _ in 0..2000 {
                let p = camera
                    + Vec3::new(
                        rng.range(-spread * 1.2, spread * 1.2),
                        rng.range(-1.0, 3.0),
                        rng.range(-spread * 1.2, spread * 1.2),
                    );
                let reach = rng.range(0.1, 8.0);
                grid.near(p, reach, &mut a);
                cull.near(p, reach, &mut b);
                assert_eq!(a, b, "count {count} spread {spread} at {p} reach {reach}");
                assert_eq!(a, brute(&bounds, p, reach));
                let capped = grid.near_capped(p, reach);
                assert_eq!(capped.total as usize, a.len());
                assert_eq!(capped.indices, a[..a.len().min(MAX_NEAR_PUSHERS)]);
            }
        }
    }

    #[test]
    fn grid_skips_non_finite_inputs() {
        let camera = Vec3::ZERO;
        let bounds = [
            (Vec3::new(1.0, 0.0, 0.0), 1.0),
            (Vec3::new(f32::NAN, 0.0, 0.0), 1.0),
            (Vec3::new(0.0, 0.0, 1.0), f32::INFINITY),
            (Vec3::new(-1.0, 0.0, 0.0), 1.0),
        ];
        let grid = PusherGrid::new(camera, &bounds);
        assert_eq!(grid.len(), 4);
        let mut out = Vec::new();
        grid.near(Vec3::ZERO, 0.5, &mut out);
        assert_eq!(out, [0, 3]);
        grid.near(Vec3::new(f32::NAN, 0.0, 0.0), 0.5, &mut out);
        assert!(out.is_empty());
        grid.near(Vec3::ZERO, f32::INFINITY, &mut out);
        assert!(out.is_empty());
        let none = PusherGrid::new(Vec3::splat(f32::NAN), &[]);
        assert!(none.is_empty());
        none.near(Vec3::ZERO, 100.0, &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn near_capped_keeps_the_smallest_indices() {
        // Twenty pushers on one point: every plant there has all twenty.
        let bounds: Vec<(Vec3, f32)> = (0..20)
            .map(|i| (Vec3::new(0.1 * i as f32, 0.0, 0.0), 2.5))
            .collect();
        let grid = PusherGrid::new(Vec3::ZERO, &bounds);
        let capped = grid.near_capped(Vec3::ZERO, 0.5);
        assert_eq!(capped.total, 20);
        assert_eq!(capped.indices, (0..MAX_NEAR_PUSHERS as u32).collect::<Vec<_>>());
    }

    /// Three upright stems 0.5 m apart along x, 1.2 m tall.
    fn stems() -> (SpeciesTable, ContactTable) {
        use crate::foliage_dynamics::contact::{RigidStem, rigid_stem_plant};
        let stems: Vec<RigidStem> = (0..3)
            .map(|i| RigidStem {
                root: [0.5 * i as f32, 0.0, 0.0],
                tip: [0.5 * i as f32, 1.2, 0.0],
                radius_m: 0.03 + 0.01 * i as f32,
                mass_kg: 0.2,
                stiffness: 4.0,
            })
            .collect();
        let model = rigid_stem_plant(&stems, 0.1, 0.6);
        let sp = SpeciesTable::new(&model, 1.0 / 60.0, 16);
        let table = ContactTable::new(&model, &sp);
        (sp, table)
    }

    #[test]
    fn bone_hit_mirror_matches_the_rest_contact_test() {
        use crate::foliage_dynamics::contact::{pose_from_angles, rest_contact};
        use crate::foliage_dynamics::runtime::RootFrame;
        let (sp, table) = stems();
        let pose = pose_from_angles(&sp, &vec![[0.0; 2]; sp.bones], &RootFrame::IDENTITY);
        let mut rng = Rng(0x2545_f491);
        let mut hits = 0;
        for _ in 0..400 {
            let a = Vec3::new(rng.range(-0.5, 1.5), rng.range(0.0, 1.4), rng.range(-0.4, 0.4));
            let b = a + Vec3::new(rng.range(-0.3, 0.3), rng.range(-0.3, 0.3), rng.range(-0.3, 0.3));
            let caps = [
                PusherCapsule::new(a, b, rng.range(0.02, 0.2)),
                PusherCapsule::new(b, b + Vec3::Y * 0.1, rng.range(0.02, 0.1)),
            ];
            let mirror = mirror_bone_hits(&sp, &table, &pose, &[(7, &caps)]);
            assert_eq!(mirror.len(), sp.bones);
            let mut deepest: Option<(u16, f32, [f32; 3])> = None;
            for (bone, hit) in mirror.iter().enumerate() {
                if let Some(h) = hit {
                    assert_eq!(h.pusher, 7);
                    assert!(h.depth > 0.0);
                    if deepest.is_none_or(|d| h.depth > d.1) {
                        deepest = Some((bone as u16, h.depth, h.point));
                    }
                }
            }
            // The rest test only runs the bone test past its cylinder pre-test, which every
            // bone contact passes.
            assert_eq!(
                deepest,
                rest_contact(&sp, &table, &caps, 0.0),
                "capsules {caps:?}"
            );
            hits += usize::from(deepest.is_some());
        }
        assert!(hits > 40, "the fixture makes contacts: {hits}");
    }

    #[test]
    fn bone_hits_keep_the_first_pusher_on_a_tie() {
        let (sp, table) = stems();
        let pose = crate::foliage_dynamics::contact::pose_from_angles(
            &sp,
            &vec![[0.0; 2]; sp.bones],
            &crate::foliage_dynamics::runtime::RootFrame::IDENTITY,
        );
        let cap = [PusherCapsule::new(
            Vec3::new(0.0, 0.5, 0.05),
            Vec3::new(0.0, 0.9, 0.05),
            0.1,
        )];
        let far = [PusherCapsule::new(
            Vec3::new(9.0, 0.5, 0.0),
            Vec3::new(9.0, 0.9, 0.0),
            0.1,
        )];
        let hits = mirror_bone_hits(&sp, &table, &pose, &[(3, &far), (4, &cap), (5, &cap)]);
        let first = hits[0].expect("bone 0 touches the capsule");
        assert_eq!(first.pusher, 4);
        assert!(hits[1].is_none() && hits[2].is_none());
        // More than MAX_PUSHER_CAPSULES capsules: the extra ones are not tested.
        let mut many = vec![far[0]; MAX_PUSHER_CAPSULES];
        many.push(cap[0]);
        assert!(mirror_bone_hits(&sp, &table, &pose, &[(0, &many)])[0].is_none());
    }

    #[test]
    fn contact_tables_pack_headers_then_bones() {
        let (sp, table) = stems();
        let words = pack_contact_tables(&[(&sp, &table), (&sp, &table)]);
        let nb = sp.bones as u32;
        assert_eq!(words.len(), 2 + 4 * sp.bones);
        assert_eq!(words[0], [nb, 2, 0, 0]);
        assert_eq!(words[1], [nb, 2 + 2 * nb, 0, 0]);
        for b in 0..sp.bones {
            let e = words[2 + 2 * b];
            let seg = sub3(sp.tips[b], sp.rest_pivot[b]);
            assert_eq!([e[0], e[1], e[2]].map(f32::from_bits), seg);
            assert_eq!(f32::from_bits(e[3]), table.capsule_radius[b]);
            assert_eq!(words[3 + 2 * b], [u32::from(table.points[b]), 0, 0, 0]);
        }
        assert_eq!(pack_contact_tables(&[]), vec![[0u32; 4]]);
    }

    #[test]
    fn plant_frame_maps_like_the_affine_map() {
        use regia_core::math::Quat;
        let world = Affine3A::from_scale_rotation_translation(
            Vec3::splat(1.7),
            Quat::from_rotation_y(0.8) * Quat::from_rotation_x(0.05),
            Vec3::new(12.0, -3.0, 40.5),
        );
        let to_object = world.inverse();
        let frame = ContactPlantFrame::new(&to_object, 1.7, 9, 1);
        assert_eq!((frame.bone_base, frame.species), (9, 1));
        let mut rng = Rng(0x1234_5677);
        for _ in 0..50 {
            let p = Vec3::new(
                rng.range(-20.0, 40.0),
                rng.range(-5.0, 5.0),
                rng.range(20.0, 60.0),
            );
            let want = to_object.transform_point3(p);
            assert!((frame.point_to_object(p) - want).length() < 1e-4, "{p}");
        }
        let c = PusherCapsule::new(Vec3::new(12.0, 0.0, 40.0), Vec3::new(12.0, 1.0, 40.0), 0.34);
        let local = frame.capsule_to_object(&c);
        assert!((local.radius - 0.2).abs() < 1e-6);
        assert!((local.a - to_object.transform_point3(c.a)).length() < 1e-5);
    }

    #[test]
    fn force_mirror_matches_modal_contact_force_for_one_pusher() {
        use crate::foliage_dynamics::contact::{
            LocalPusher, PusherDrive, modal_contact_force, posed_with_correction,
        };
        use crate::foliage_dynamics::runtime::{ModalBank, RootFrame};
        let (sp, table) = stems();
        let modes = sp.modes;
        let mut bank = ModalBank::new(vec![sp.clone()], vec![0]);
        let mut rng = Rng(0x51ed_27a3);
        let frame = ContactPlantFrame::new(&Affine3A::IDENTITY, 1.0, 0, 0);
        let (mut touched, mut capped) = (0, 0);
        for _ in 0..300 {
            let q: Vec<f32> = (0..modes).map(|_| rng.range(-0.02, 0.02)).collect();
            let qd: Vec<f32> = (0..modes).map(|_| rng.range(-0.3, 0.3)).collect();
            bank.set_plant_state(0, &q, &qd);
            let a = Vec3::new(rng.range(-0.3, 1.3), rng.range(0.1, 1.3), rng.range(-0.25, 0.25));
            let b = a + Vec3::new(rng.range(-0.3, 0.3), rng.range(-0.3, 0.3), rng.range(-0.3, 0.3));
            let caps = vec![
                PusherCapsule::new(a, b, rng.range(0.02, 0.2)),
                PusherCapsule::new(b, b + Vec3::Y * 0.1, rng.range(0.02, 0.1)),
            ];
            let velocity = [rng.range(-3.0, 3.0), rng.range(-0.5, 0.5), rng.range(-3.0, 3.0)];
            let (mass_kg, strength) = (rng.range(0.0, 80.0), rng.range(0.0, 1.5));
            let local = LocalPusher {
                index: 0,
                capsules: caps.clone(),
                velocity,
                drive: PusherDrive::Driven,
                mass_kg,
                kinetic_j: 0.0,
                strength,
            };
            let (want, _) = modal_contact_force(&sp, &table, &bank, 0, &local, &RootFrame::IDENTITY);
            let pose = posed_with_correction(
                &sp,
                &bank.q(0, false),
                &bank.forces(0, false),
                &[],
                &RootFrame::IDENTITY,
            );
            let hits = mirror_bone_hits(&sp, &table, &pose, &[(0, caps.as_slice())]);
            let rates: Vec<f32> = (0..modes).map(|k| bank.mode_state(0, k, false)[1]).collect();
            let motion = PusherMotion {
                velocity: Vec3::from_array(velocity),
                mass_kg,
                strength,
            };
            let got = mirror_bone_forces(&sp, &frame, &hits, &rates, &[0], &[motion]);
            assert_eq!(got.len(), sp.bones);
            let mut expected = vec![[0.0f32; 3]; sp.bones];
            for f in &want {
                expected[usize::from(f.bone)] = f.force;
            }
            for (b, (g, e)) in got.iter().zip(&expected).enumerate() {
                let scale = e.iter().fold(1.0f32, |m, c| m.max(c.abs()));
                for (gc, ec) in g.iter().zip(e) {
                    assert!(
                        (gc - ec).abs() <= 1e-5 * scale,
                        "bone {b}: mirror {g:?}, modal_contact_force {e:?} (capsules {caps:?})"
                    );
                }
            }
            touched += usize::from(!want.is_empty());
            let total = got.iter().fold([0.0f32; 3], |t, f| add3(t, *f));
            let cap = mass_kg * dot3(velocity, velocity).sqrt() / MOMENTUM_DT_EFF_S;
            capped += usize::from(
                !want.is_empty() && (dot3(total, total).sqrt() - cap).abs() <= 1e-3 * cap.max(1.0),
            );
        }
        assert!(touched > 40, "the fixture makes contacts: {touched}");
        assert!(capped > 0, "the fixture reaches the momentum cap");
    }

    #[test]
    fn force_cap_applies_per_pusher() {
        let (sp, _) = stems();
        let frame = ContactPlantFrame::new(&Affine3A::IDENTITY, 1.0, 0, 0);
        let hit = |pusher: u32| {
            Some(BoneHit {
                pusher,
                depth: 0.05,
                point: [0.0, 1.0, 0.0],
                normal: [0.0, 0.0, 1.0],
            })
        };
        let hits = vec![hit(0), hit(1), None];
        let slow = PusherMotion {
            velocity: Vec3::new(0.0, 0.0, 0.1),
            mass_kg: 1.0,
            strength: 1.0,
        };
        let heavy = PusherMotion { mass_kg: 1e6, ..slow };
        let qd = vec![0.0; sp.modes];
        let free = mirror_bone_forces(&sp, &frame, &hits, &qd, &[], &[slow, heavy]);
        let capped = mirror_bone_forces(&sp, &frame, &hits, &qd, &[0, 1], &[slow, heavy]);
        assert_eq!(free[2], [0.0; 3]);
        assert!(
            free[0][2] > 1.0,
            "the free force is past the light pusher's cap: {free:?}"
        );
        // The light pusher's bone is held to `m |v| / 0.25 s`; the heavy one's is not touched.
        assert!(
            (capped[0][2] - 0.1 / MOMENTUM_DT_EFF_S).abs() <= 1e-6,
            "{capped:?}"
        );
        assert_eq!(capped[1], free[1]);
        // A strength of 0 or a negative one gives no force.
        let none = PusherMotion {
            strength: -1.0,
            ..heavy
        };
        assert_eq!(
            mirror_bone_forces(&sp, &frame, &hits, &qd, &[1], &[none, none])[1],
            [0.0; 3]
        );
    }

    #[test]
    fn force_tables_pack_headers_then_shapes() {
        let (sp, _) = stems();
        let words = pack_force_tables(&[&sp, &sp]);
        let shapes = sp.modes * sp.bones;
        assert_eq!(words.len(), 2 + 2 * shapes);
        let omega = std::f32::consts::PI / (2.0 * sp.dt);
        assert_eq!(words[0], [sp.modes as u32, sp.bones as u32, 2, omega.to_bits()]);
        assert_eq!(words[1][2], 2 + shapes as u32);
        for (e, d) in words[2..2 + shapes].iter().zip(&sp.displacement_shapes) {
            assert_eq!([e[0], e[1], e[2]].map(f32::from_bits), *d);
            assert_eq!(e[3], 0);
        }
        assert_eq!(pack_force_tables(&[]), vec![[0u32; 4]]);
    }
}
