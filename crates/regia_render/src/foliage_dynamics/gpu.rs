// SPDX-License-Identifier: MPL-2.0
//! The T1 GPU passes (spec 141 § 4.1-4.4, `shaders/foliage_modal.wgsl`): the modal step, one
//! dispatch per elapsed tick (at most [`MAX_TICKS_PER_FRAME`]), ping-ponged so the previous tick
//! stays readable, then the bone pass that writes every bone's rotation and pivot for the previous
//! and the current tick. The species tables are flattened once; the plants are uploaded sorted by
//! species (the layout spec 141 § 15.3 measured). [`FoliageModalGpu`] is the host the frame's
//! foliage passes drive; the vertex stages read [`FoliageModalGpu::bones_buffer`]. Queued state
//! deltas (a T2 release, [`FoliageModalGpu::add_plant_state`]) are added on the device before the
//! first modal step.

use std::collections::BTreeMap;

use super::runtime::{MAX_TICKS_PER_FRAME, ModalBank, PlantInput, PointForce, SpeciesTable};
use super::{MAX_PLANT_BONES, MAX_PLANT_MODES, MAX_WIND_SAMPLES};
use crate::{RenderDevice, RenderError};

/// `vec4` per plant in the plant buffer: the record and seven per tick slot.
pub const PLANT_STRIDE_VEC4: usize = 1 + 7 * MAX_TICKS_PER_FRAME as usize;

/// `vec4` per plant in the auxiliary buffers (four sample forces, the flutter phase, the root
/// displacement and tilt).
pub const AUX_STRIDE_VEC4: usize = 7;

/// Point forces per frame the pass reads at most.
pub const MAX_POINT_FORCES: usize = 256;

/// Plants whose queued state deltas one frame applies at most; the rest stay queued for the next
/// frame that records ticks.
pub const MAX_STATE_DELTAS: usize = 256;

/// `vec4` per state delta entry (`deltas` in `shaders/foliage_modal.wgsl`): the plant, then two
/// modes' `[dq, dq̇]` per `vec4`.
pub const DELTA_STRIDE_VEC4: usize = 1 + MAX_PLANT_MODES.div_ceil(2);

/// The flattened species tables (`tables` in `shaders/foliage_modal.wgsl`), as `u32` words.
pub fn pack_species_tables(species: &[SpeciesTable]) -> Vec<u32> {
    let header_words = species.len() * 16;
    let mut body: Vec<[u32; 4]> = Vec::new();
    let mut headers: Vec<[u32; 4]> = Vec::new();
    let base = species.len() * 4;
    let f = |x: f32| x.to_bits();
    for sp in species {
        let at = |body: &Vec<[u32; 4]>| (base + body.len()) as u32;
        let mode_off = at(&body);
        for k in 0..sp.modes {
            let t = &sp.transitions[k];
            body.push(t.a.map(f));
            body.push([f(t.b[0]), f(t.b[1]), f(sp.omega[k]), f(sp.zeta[k])]);
            let g = sp.participation[k];
            body.push([f(g[0]), f(g[1]), f(g[2]), 0]);
        }
        let proj_off = at(&body);
        for w in &sp.wind_projections {
            body.push([f(w[0]), f(w[1]), f(w[2]), 0]);
        }
        let sample_off = at(&body);
        for s in 0..sp.samples {
            body.push([f(sp.sample_drag[s]), f(sp.sample_mass[s]), 0, 0]);
        }
        let bone_off = at(&body);
        for b in 0..sp.bones {
            let p = sp.rest_pivot[b];
            body.push([f(p[0]), f(p[1]), f(p[2]), u32::from(sp.parent[b])]);
            let a = sp.axis0[b];
            body.push([f(a[0]), f(a[1]), f(a[2]), 0]);
            let a = sp.axis1[b];
            body.push([f(a[0]), f(a[1]), f(a[2]), 0]);
        }
        let shape_off = at(&body);
        for phi in &sp.angle_shapes {
            body.push([f(phi[0]), f(phi[1]), 0, 0]);
        }
        let residual_off = at(&body);
        for r in &sp.residual {
            body.push([f(r[0][0]), f(r[0][1]), f(r[0][2]), 0]);
            body.push([f(r[1][0]), f(r[1][1]), f(r[1][2]), 0]);
        }
        let dshape_off = at(&body);
        for d in &sp.displacement_shapes {
            body.push([f(d[0]), f(d[1]), f(d[2]), 0]);
        }
        let bproj_off = at(&body);
        for w in &sp.bone_projections {
            body.push([f(w[0]), f(w[1]), f(w[2]), 0]);
        }
        let bdrag_off = at(&body);
        for (c, s) in sp.bone_drag.iter().zip(&sp.bone_sample) {
            body.push([f(*c), u32::from(*s), 0, 0]);
        }
        headers.push([sp.modes as u32, sp.samples as u32, sp.bones as u32, mode_off]);
        headers.push([proj_off, sample_off, bone_off, shape_off]);
        headers.push([residual_off, dshape_off, bproj_off, bdrag_off]);
        headers.push([
            f(sp.reconfiguration),
            f(sp.leaf_width_m),
            f(sp.alpha_max),
            f(sp.dt),
        ]);
    }
    let mut out = Vec::with_capacity(header_words + body.len() * 4);
    for v in headers.iter().chain(&body) {
        out.extend_from_slice(v);
    }
    if out.is_empty() {
        out.extend_from_slice(&[0; 4]);
    }
    out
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

fn words(w: &[u32]) -> Vec<u8> {
    w.iter().flat_map(|x| x.to_le_bytes()).collect()
}

/// The pass uniform (`Params` in `shaders/foliage_modal.wgsl`), one per tick slot; the
/// state-delta pass has its own.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ModalParams {
    /// Plants, modes per plant record, point forces, tick slot.
    counts: [u32; 4],
    /// Most bones per plant, plants per modal dispatch row, bone workgroups per dispatch layer,
    /// bone stride (the next power of two of the most bones).
    dims: [u32; 4],
    /// Queued state deltas, 1 when the modal step adds the per-bone contact forces (else 0), 0, 0.
    flags: [u32; 4],
}

impl ModalParams {
    /// The uniform's bytes, in member order.
    fn bytes(&self) -> Vec<u8> {
        words(&[self.counts, self.dims, self.flags].concat())
    }
}

/// The contract row for `ModalParams` (ADR-3002 ratchet, ADR-11700).
pub(crate) fn contract_rows() -> Vec<crate::ContractRow> {
    vec![crate::contract_row!(
        "foliage_modal.wgsl",
        "Params",
        ModalParams { counts, dims, flags }
    )]
}

/// Converts a resolved GPU timestamp pair (`begin`, `end`) to milliseconds per dispatch batch.
///
/// Returns `None` when either timestamp is zero (unresolved), `end <= begin` (equal or reversed),
/// or `period_ns` is not finite and strictly positive (ADR-11316).
pub fn timestamp_interval_ms(begin: u64, end: u64, period_ns: f64, batch: u32) -> Option<f64> {
    if begin == 0 || end == 0 || !period_ns.is_finite() || period_ns <= 0.0 {
        return None;
    }
    let ticks = end.checked_sub(begin).filter(|ticks| *ticks > 0)?;
    let ms = ticks as f64 * period_ns / 1e6 / f64::from(batch.max(1));
    ms.is_finite().then_some(ms)
}

/// Decodes the four resolved `u64` timestamps (eight little-endian `u32` words) written by
/// [`FoliageModalGpu`] into `[modal_ms, bones_ms]`, returning `None` when the slice is too short,
/// either timestamp pair is unresolved, equal, or reversed, or `period_ns` is invalid (ADR-11316).
pub fn decode_modal_pass_ms(words: &[u32], period_ns: f64, batch: u32) -> Option<[f64; 2]> {
    if words.len() < 8 {
        return None;
    }
    let t = |i: usize| u64::from(words[2 * i]) | (u64::from(words[2 * i + 1]) << 32);
    let modal = timestamp_interval_ms(t(0), t(1), period_ns, batch)?;
    let bones = timestamp_interval_ms(t(2), t(3), period_ns, batch)?;
    Some([modal, bones])
}

/// The T1 modal and bone passes for one bank of plants.
pub struct FoliageModalGpu {
    modal: wgpu::ComputePipeline,
    bones: wgpu::ComputePipeline,
    delta: wgpu::ComputePipeline,
    modal_layout: wgpu::BindGroupLayout,
    bone_layout: wgpu::BindGroupLayout,
    delta_layout: wgpu::BindGroupLayout,
    params: Vec<wgpu::Buffer>,
    delta_params: wgpu::Buffer,
    deltas: wgpu::Buffer,
    pending: BTreeMap<u32, Vec<[f32; 2]>>,
    tables: wgpu::Buffer,
    plants: wgpu::Buffer,
    state: [wgpu::Buffer; 2],
    aux: [wgpu::Buffer; 2],
    points: wgpu::Buffer,
    bones_out: wgpu::Buffer,
    contact: wgpu::Buffer,
    contact_armed: bool,
    plant_words: Vec<u32>,
    plant_count: u32,
    stride_modes: u32,
    max_bones: u32,
    total_bones: u32,
    cur: usize,
    stamps: Option<Stamps>,
}

/// Pass timestamps: modal (first tick's begin, last tick's end) and bones.
struct Stamps {
    set: wgpu::QuerySet,
    resolve: wgpu::Buffer,
    batch: u32,
}

impl FoliageModalGpu {
    /// Creates the passes and the buffers for `bank`'s species and plants (state at rest).
    ///
    /// # Errors
    ///
    /// [`RenderError`] when the shader does not build or a buffer exceeds the device's binding
    /// size, or a rig exceeds the 256-bone limit.
    pub fn new(device: &RenderDevice, bank: &ModalBank) -> Result<Self, RenderError> {
        let _span = tracing::info_span!("foliage_dynamics::gpu_new", plants = bank.plants()).entered();
        let d = &device.device;
        let max_bones = bank
            .plant_species()
            .iter()
            .filter_map(|s| bank.species().get(*s as usize))
            .map(|sp| sp.bones)
            .max()
            .unwrap_or(0);
        if max_bones > MAX_PLANT_BONES {
            return Err(RenderError::UploadTooLarge(format!(
                "foliage rig of {max_bones} bones, at most {MAX_PLANT_BONES} per plant"
            )));
        }
        let max_bones = max_bones as u32;
        // Packed small rigs use at most 64 cache slots; larger rigs use their padded stride.
        // Specializing the arrays keeps their allocation from limiting small-rig occupancy.
        let cache_defs: &[&str] = match max_bones {
            0..=64 => &["FOLIAGE_CACHE_64"],
            65..=128 => &["FOLIAGE_CACHE_128"],
            _ => &[],
        };
        let module = crate::lens::shader_module(
            &device.tracked(),
            "foliage modal",
            include_str!("../../shaders/foliage_modal.wgsl"),
            "foliage_modal.wgsl",
            cache_defs,
        )?;
        let modal_layout = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("foliage modal bgl"),
            entries: &[
                uniform_entry(0),
                storage_entry(1, true),
                storage_entry(2, true),
                storage_entry(3, true),
                storage_entry(4, false),
                storage_entry(5, true),
                storage_entry(6, false),
                storage_entry(7, true),
                storage_entry(10, true),
            ],
        });
        let bone_layout = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("foliage bones bgl"),
            entries: &[
                uniform_entry(0),
                storage_entry(1, true),
                storage_entry(2, true),
                storage_entry(3, true),
                storage_entry(4, false),
                storage_entry(5, true),
                storage_entry(6, false),
                storage_entry(8, false),
            ],
        });
        let delta_layout = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("foliage state delta bgl"),
            entries: &[uniform_entry(0), storage_entry(4, false), storage_entry(9, true)],
        });
        let pipe = |layout: &wgpu::BindGroupLayout, entry: &str| {
            let pl = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some(entry),
                bind_group_layouts: &[Some(layout)],
                immediate_size: 0,
            });
            d.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(entry),
                layout: Some(&pl),
                module: &module,
                entry_point: Some(entry),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                cache: crate::pipeline_cache::cache_for(d).as_deref(),
            })
        };
        let modal = pipe(&modal_layout, "modal_step");
        let bones = pipe(&bone_layout, "bone_pass");
        let delta = pipe(&delta_layout, "state_delta");

        let species = bank.species();
        let n = bank.plants();
        let stride_modes = bank.stride_modes().max(1);
        let tables_words = pack_species_tables(species);
        let mut plant_words = vec![0u32; (n * PLANT_STRIDE_VEC4 * 4).max(4)];
        let mut bone_base = 0u32;
        for (i, s) in bank.plant_species().iter().enumerate() {
            let bones = species.get(*s as usize).map_or(0, |sp| sp.bones as u32);
            plant_words[i * PLANT_STRIDE_VEC4 * 4] = *s;
            plant_words[i * PLANT_STRIDE_VEC4 * 4 + 1] = bone_base;
            bone_base += bones;
            for t in 0..MAX_TICKS_PER_FRAME as usize {
                // An identity tilt in every slot.
                let at = (i * PLANT_STRIDE_VEC4 + 1 + t * 7 + 6) * 4;
                plant_words[at + 3] = 1.0f32.to_bits();
            }
        }
        let limit = d.limits().max_storage_buffer_binding_size;
        let sizes = [
            (tables_words.len() * 4) as u64,
            (plant_words.len() * 4) as u64,
            (n * stride_modes * 8).max(8) as u64,
            u64::from(bone_base.max(1)) * 64,
            u64::from(bone_base.max(1)) * 16,
        ];
        if let Some(too) = sizes.iter().find(|s| **s > limit) {
            return Err(RenderError::UploadTooLarge(format!(
                "foliage modal buffer of {too} bytes, the device binds {limit}"
            )));
        }
        let usage = wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::COPY_SRC;
        let buffer = |label: &str, size: u64| {
            d.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: size.max(16),
                usage,
                mapped_at_creation: false,
            })
        };
        let tables = buffer("foliage tables", sizes[0]);
        device.queue.write_buffer(&tables, 0, &words(&tables_words));
        let plants = buffer("foliage plants", sizes[1]);
        device.queue.write_buffer(&plants, 0, &words(&plant_words));
        let state = [
            buffer("foliage state a", sizes[2]),
            buffer("foliage state b", sizes[2]),
        ];
        let aux_size = (n * AUX_STRIDE_VEC4 * 16).max(16) as u64;
        let aux = [
            buffer("foliage aux a", aux_size),
            buffer("foliage aux b", aux_size),
        ];
        // Rest state: zeros, with an identity tilt in the aux buffers.
        let mut aux_rest = vec![0u32; n * AUX_STRIDE_VEC4 * 4];
        for i in 0..n {
            aux_rest[(i * AUX_STRIDE_VEC4 + 6) * 4 + 3] = 1.0f32.to_bits();
        }
        for a in &aux {
            device.queue.write_buffer(a, 0, &words(&aux_rest));
        }
        let points = buffer("foliage points", (MAX_POINT_FORCES * 32) as u64);
        let bones_out = buffer("foliage bones", sizes[3]);
        let contact = buffer("foliage contact forces", sizes[4]);
        let params = (0..MAX_TICKS_PER_FRAME)
            .map(|_| {
                d.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("foliage modal params"),
                    size: size_of::<ModalParams>() as u64,
                    usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                })
            })
            .collect();
        let delta_params = d.create_buffer(&wgpu::BufferDescriptor {
            label: Some("foliage state delta params"),
            size: size_of::<ModalParams>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let deltas = buffer(
            "foliage state deltas",
            (MAX_STATE_DELTAS * DELTA_STRIDE_VEC4 * 16) as u64,
        );
        Ok(Self {
            modal,
            bones,
            delta,
            modal_layout,
            bone_layout,
            delta_layout,
            params,
            delta_params,
            deltas,
            pending: BTreeMap::new(),
            tables,
            plants,
            state,
            aux,
            points,
            bones_out,
            contact,
            contact_armed: false,
            plant_words,
            plant_count: n as u32,
            stride_modes: stride_modes as u32,
            max_bones,
            total_bones: bone_base,
            cur: 0,
            stamps: None,
        })
    }

    /// Records GPU timestamps around the modal passes and the bone pass from now on, when the
    /// device has `TIMESTAMP_QUERY` (returns whether it does). `batch` > 1 repeats each dispatch
    /// that many times inside its pass (some drivers stamp a small pass as nearly free) and
    /// [`FoliageModalGpu::pass_ms`] divides by it; a batched frame's state is not a simulation
    /// result (measurement only).
    pub fn enable_timestamps(&mut self, device: &RenderDevice, batch: u32) -> bool {
        if !device.device.features().contains(wgpu::Features::TIMESTAMP_QUERY) {
            return false;
        }
        let set = device.device.create_query_set(&wgpu::QuerySetDescriptor {
            label: Some("foliage modal stamps"),
            ty: wgpu::QueryType::Timestamp,
            count: 4,
        });
        let resolve = device.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("foliage modal stamps resolve"),
            size: 32,
            usage: wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        self.stamps = Some(Stamps {
            set,
            resolve,
            batch: batch.max(1),
        });
        true
    }

    /// The last frame's GPU time of the modal passes (all ticks) and of the bone pass, ms, per
    /// dispatch batch; `None` without timestamps or when either timestamp pair is unresolved,
    /// equal, or reversed, or the device reports a non-positive timestamp period (ADR-11316).
    ///
    /// # Errors
    ///
    /// [`RenderError`] when the readback fails.
    pub fn pass_ms(&self, device: &RenderDevice) -> Result<Option<[f64; 2]>, RenderError> {
        let Some(st) = &self.stamps else {
            return Ok(None);
        };
        let w = read_words(device, &st.resolve)?;
        let period = f64::from(device.queue.get_timestamp_period());
        Ok(decode_modal_pass_ms(&w, period, st.batch))
    }

    /// Bones the bone pass writes (the sum over the plants).
    pub fn total_bones(&self) -> u32 {
        self.total_bones
    }

    /// The bone buffer the vertex stages read: per bone `[previous rotation, previous pivot,
    /// current rotation, current pivot]` (`vec4` each), bones of plant `i` from its bone base.
    pub fn bones_buffer(&self) -> &wgpu::Buffer {
        &self.bones_out
    }

    /// The current tick's mode-major state buffer.
    pub fn state_buffer(&self) -> &wgpu::Buffer {
        &self.state[self.cur]
    }

    /// Plants in the bank.
    pub fn plants(&self) -> u32 {
        self.plant_count
    }

    /// The per-bone contact force buffer (`contact` of `foliage_modal.wgsl`): per bone (at the
    /// plant's bone base plus the bone) `[F xyz, 0]`, object space, N. The next [`FoliageModalGpu::encode_frame`] that
    /// records ticks after [`FoliageModalGpu::set_contact_forces`] or a
    /// [`FoliageContactForceGpu`](super::contact_gpu::FoliageContactForceGpu) pass adds each
    /// bone's force on its first tick, as a [`PointForce`] on that bone and tick would be
    /// (ADR-12391); later frames do not, until the buffer is written again.
    pub fn contact_forces_buffer(&self) -> &wgpu::Buffer {
        &self.contact
    }

    /// Writes per-bone contact forces (`forces[bone base + b]`, object space, N; bones past the
    /// slice keep their old values, entries past [`FoliageModalGpu::total_bones`] are dropped)
    /// and has the next frame's first tick add them, as
    /// [`FoliageModalGpu::contact_forces_buffer`] describes.
    pub fn set_contact_forces(&mut self, device: &RenderDevice, forces: &[[f32; 3]]) {
        let w: Vec<u32> = forces
            .iter()
            .take(self.total_bones as usize)
            .flat_map(|f| [f[0].to_bits(), f[1].to_bits(), f[2].to_bits(), 0])
            .collect();
        if !w.is_empty() {
            device.queue.write_buffer(&self.contact, 0, &words(&w));
        }
        self.contact_armed = true;
    }

    /// Has the next frame's first tick add the per-bone contact forces a device pass writes into
    /// [`FoliageModalGpu::contact_forces_buffer`].
    pub(crate) fn arm_contact_forces(&mut self) {
        self.contact_armed = true;
    }

    /// Whether the next frame that records ticks adds the per-bone contact forces.
    pub fn contact_forces_armed(&self) -> bool {
        self.contact_armed
    }

    /// Reads the per-bone contact forces back (`[F xyz]` per bone; tests and tools).
    ///
    /// # Errors
    ///
    /// [`RenderError`] when the readback fails.
    pub fn read_contact_forces(&self, device: &RenderDevice) -> Result<Vec<[f32; 3]>, RenderError> {
        let words = read_words(device, &self.contact)?;
        let (rows, _) = words.as_chunks::<4>();
        Ok(rows
            .iter()
            .take(self.total_bones as usize)
            .map(|r| [r[0], r[1], r[2]].map(f32::from_bits))
            .collect())
    }

    /// Sets plant `i`'s `[q_k, q̇_k]` on both kept ticks (missing modes are 0), as
    /// [`ModalBank::set_plant_state`] does on the CPU: the seed of a plant promoted from T0
    /// (spec 141 § 8.4). The writes go through `queue.write_buffer`, so they land before the next
    /// submission; an index past the bank does nothing. A state delta still queued for the plant
    /// is dropped, so a set after [`FoliageModalGpu::add_plant_state`] wins, as on the CPU.
    pub fn set_plant_state(&mut self, device: &RenderDevice, i: usize, q: &[f32], qd: &[f32]) {
        let n = self.plant_count as usize;
        if i >= n {
            return;
        }
        self.pending.remove(&(i as u32));
        for k in 0..self.stride_modes as usize {
            let pair = [
                q.get(k).copied().unwrap_or(0.0).to_bits(),
                qd.get(k).copied().unwrap_or(0.0).to_bits(),
            ];
            let offset = ((k * n + i) * 8) as u64;
            for buffer in &self.state {
                device.queue.write_buffer(buffer, offset, &words(&pair));
            }
        }
    }

    /// Queues `dq[k]`, `dqd[k]` to be added to plant `i`'s current state (missing modes add 0), as
    /// [`ModalBank::add_plant_state`] does on the CPU: a T2 release (spec 141 § 6.3 item 4). The
    /// next [`FoliageModalGpu::encode_frame`] that records ticks adds the queued deltas on the device
    /// before its first modal step, without a readback, so the previous tick the bone pass reads
    /// includes them, as on the CPU. Deltas queued for one plant sum. At most
    /// [`MAX_STATE_DELTAS`] plants are applied per frame, in plant order; the rest wait for the
    /// next frame. An index past the bank does nothing.
    pub fn add_plant_state(&mut self, i: usize, dq: &[f32], dqd: &[f32]) {
        if i >= self.plant_count as usize {
            return;
        }
        let modes = self.stride_modes as usize;
        let slot = self
            .pending
            .entry(i as u32)
            .or_insert_with(|| vec![[0.0; 2]; modes]);
        for (k, pair) in slot.iter_mut().enumerate() {
            pair[0] += dq.get(k).copied().unwrap_or(0.0);
            pair[1] += dqd.get(k).copied().unwrap_or(0.0);
        }
    }

    /// Plants with a queued state delta that no frame has applied yet.
    pub fn pending_state_deltas(&self) -> usize {
        self.pending.len()
    }

    /// Integrates `ticks.len()` ticks (at most [`MAX_TICKS_PER_FRAME`]; extra entries are ignored)
    /// with `ticks[t][i]` plant `i`'s input on tick `t`, the point forces of each tick
    /// (`points[t]`), then rebuilds the bones for the last two ticks, in a command buffer of its
    /// own that it submits. Zero ticks rebuilds nothing.
    pub fn run_frame(
        &mut self,
        device: &RenderDevice,
        ticks: &[Vec<PlantInput>],
        points: &[Vec<PointForce>],
    ) {
        let mut enc = device
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("foliage modal"),
            });
        if self.encode_frame(device, &mut enc, ticks, points) {
            device.queue.submit([enc.finish()]);
        }
    }

    /// [`FoliageModalGpu::run_frame`]'s passes recorded into the caller's `encoder`, so a frame
    /// can order them with its own passes (contact before the bone pass's consumers, the bone
    /// buffer before the vertex stages) and submit them in one command buffer. The plant inputs,
    /// point forces and per-tick parameters are written with `queue.write_buffer`, which the
    /// queue applies before the next submission. The state and bone buffers hold the new ticks
    /// once the caller submits `encoder`; submit it before the next frame, readback or
    /// [`FoliageModalGpu::pass_ms`]. Returns whether any pass was recorded (zero ticks or zero
    /// plants record nothing).
    pub fn encode_frame(
        &mut self,
        device: &RenderDevice,
        encoder: &mut wgpu::CommandEncoder,
        ticks: &[Vec<PlantInput>],
        points: &[Vec<PointForce>],
    ) -> bool {
        let run = ticks.len().min(MAX_TICKS_PER_FRAME as usize);
        if run == 0 || self.plant_count == 0 {
            return false;
        }
        let _span = tracing::info_span!(
            "foliage_dynamics::gpu_frame",
            ticks = run,
            plants = self.plant_count
        )
        .entered();
        let n = self.plant_count as usize;
        self.encode_state_deltas(device, encoder);
        for (t, inputs) in ticks.iter().take(run).enumerate() {
            for i in 0..n {
                let input = inputs.get(i).copied().unwrap_or_default();
                let at = (i * PLANT_STRIDE_VEC4 + 1 + t * 7) * 4;
                let w = &mut self.plant_words[at..at + 28];
                for s in 0..MAX_WIND_SAMPLES {
                    for c in 0..4 {
                        w[s * 4 + c] = input.wind[s][c].to_bits();
                    }
                }
                for c in 0..3 {
                    w[16 + c] = input.ground_acceleration[c].to_bits();
                    w[20 + c] = input.root.translation[c].to_bits();
                }
                w[19] = 0;
                w[23] = 0;
                for c in 0..4 {
                    w[24 + c] = input.root.tilt[c].to_bits();
                }
            }
        }
        device
            .queue
            .write_buffer(&self.plants, 0, &words(&self.plant_words));
        let mut pw = Vec::new();
        for (t, list) in points.iter().take(run).enumerate() {
            for p in list {
                if pw.len() / 8 >= MAX_POINT_FORCES {
                    break;
                }
                pw.extend_from_slice(&[p.plant, u32::from(p.bone), t as u32, 0]);
                pw.extend_from_slice(&[
                    p.force[0].to_bits(),
                    p.force[1].to_bits(),
                    p.force[2].to_bits(),
                    0,
                ]);
            }
        }
        let point_count = (pw.len() / 8) as u32;
        if !pw.is_empty() {
            device.queue.write_buffer(&self.points, 0, &words(&pw));
        }
        let row = 65_535u32;
        let contact = u32::from(self.contact_armed);
        self.contact_armed = false;
        for (t, p) in self.params.iter().enumerate() {
            let params = ModalParams {
                counts: [self.plant_count, self.stride_modes, point_count, t as u32],
                dims: [
                    self.max_bones,
                    row * 64,
                    row,
                    self.max_bones.max(1).next_power_of_two(),
                ],
                flags: [0, if t == 0 { contact } else { 0 }, 0, 0],
            };
            device.queue.write_buffer(p, 0, &params.bytes());
        }
        let d = &device.device;
        let group =
            |layout: &wgpu::BindGroupLayout, params: &wgpu::Buffer, read: usize, with_points: bool| {
                let write = 1 - read;
                let mut entries = vec![
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: params.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: self.tables.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: self.plants.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: self.state[read].as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 4,
                        resource: self.state[write].as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 5,
                        resource: self.aux[read].as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 6,
                        resource: self.aux[write].as_entire_binding(),
                    },
                ];
                if with_points {
                    entries.push(wgpu::BindGroupEntry {
                        binding: 10,
                        resource: self.contact.as_entire_binding(),
                    });
                }
                entries.push(if with_points {
                    wgpu::BindGroupEntry {
                        binding: 7,
                        resource: self.points.as_entire_binding(),
                    }
                } else {
                    wgpu::BindGroupEntry {
                        binding: 8,
                        resource: self.bones_out.as_entire_binding(),
                    }
                });
                d.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("foliage modal"),
                    layout,
                    entries: &entries,
                })
            };
        let enc = encoder;
        let groups = (n as u32).div_ceil(64);
        let (gx, gy) = if groups <= row {
            (groups, 1)
        } else {
            (row, groups.div_ceil(row))
        };
        let mut read = self.cur;
        let batch = self.stamps.as_ref().map_or(1, |s| s.batch);
        for t in 0..run {
            let bg = group(&self.modal_layout, &self.params[t], read, true);
            let stamp = self.stamps.as_ref().map(|s| wgpu::ComputePassTimestampWrites {
                query_set: &s.set,
                beginning_of_pass_write_index: (t == 0).then_some(0),
                end_of_pass_write_index: (t + 1 == run).then_some(1),
            });
            let mut pass = enc.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("foliage modal step"),
                timestamp_writes: stamp,
            });
            pass.set_pipeline(&self.modal);
            pass.set_bind_group(0, &bg, &[]);
            for _ in 0..batch {
                pass.dispatch_workgroups(gx, gy, 1);
            }
            drop(pass);
            read = 1 - read;
        }
        // `read` now names the current tick; the bone pass reads the previous one as `state_in`.
        let bg = group(&self.bone_layout, &self.params[0], 1 - read, false);
        {
            let stamp = self.stamps.as_ref().map(|s| wgpu::ComputePassTimestampWrites {
                query_set: &s.set,
                beginning_of_pass_write_index: Some(2),
                end_of_pass_write_index: Some(3),
            });
            let mut pass = enc.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("foliage bone pass"),
                timestamp_writes: stamp,
            });
            pass.set_pipeline(&self.bones);
            pass.set_bind_group(0, &bg, &[]);
            for _ in 0..batch {
                let bone_stride = self.max_bones.max(1).next_power_of_two();
                let plants_per_group = (64 / bone_stride).max(1);
                let groups = (n as u32).div_ceil(plants_per_group);
                pass.dispatch_workgroups(1, groups.min(row), groups.div_ceil(row));
            }
        }
        if let Some(s) = &self.stamps {
            enc.resolve_query_set(&s.set, 0..4, &s.resolve, 0);
        }
        self.cur = read;
        true
    }

    /// Records the `state_delta` pass for up to [`MAX_STATE_DELTAS`] queued plants into `encoder`;
    /// it adds them to the current state buffer in place.
    fn encode_state_deltas(&mut self, device: &RenderDevice, encoder: &mut wgpu::CommandEncoder) {
        if self.pending.is_empty() {
            return;
        }
        let mut dw: Vec<u32> =
            Vec::with_capacity(MAX_STATE_DELTAS.min(self.pending.len()) * DELTA_STRIDE_VEC4 * 4);
        while dw.len() / (DELTA_STRIDE_VEC4 * 4) < MAX_STATE_DELTAS {
            let Some((plant, pairs)) = self.pending.pop_first() else {
                break;
            };
            let mut entry = [0u32; DELTA_STRIDE_VEC4 * 4];
            entry[0] = plant;
            for (k, pair) in pairs.iter().take(2 * (DELTA_STRIDE_VEC4 - 1)).enumerate() {
                entry[4 + 2 * k] = pair[0].to_bits();
                entry[4 + 2 * k + 1] = pair[1].to_bits();
            }
            dw.extend_from_slice(&entry);
        }
        let count = (dw.len() / (DELTA_STRIDE_VEC4 * 4)) as u32;
        let _span = tracing::info_span!("foliage_dynamics::gpu_state_delta", plants = count).entered();
        device.queue.write_buffer(&self.deltas, 0, &words(&dw));
        let params = ModalParams {
            counts: [self.plant_count, self.stride_modes, 0, 0],
            dims: [0; 4],
            flags: [count, 0, 0, 0],
        };
        device.queue.write_buffer(&self.delta_params, 0, &params.bytes());
        let bg = device.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("foliage state delta"),
            layout: &self.delta_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: self.delta_params.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: self.state[self.cur].as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 9,
                    resource: self.deltas.as_entire_binding(),
                },
            ],
        });
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("foliage state delta"),
            timestamp_writes: None,
        });
        pass.set_pipeline(&self.delta);
        pass.set_bind_group(0, &bg, &[]);
        pass.dispatch_workgroups(count.div_ceil(64), 1, 1);
    }

    /// Reads the current tick's mode-major state back (`k * plants + i`; tests and tools).
    ///
    /// # Errors
    ///
    /// [`RenderError`] when the readback fails.
    pub fn read_state(&self, device: &RenderDevice) -> Result<Vec<[f32; 2]>, RenderError> {
        let words = read_words(device, &self.state[self.cur])?;
        let (pairs, _) = words.as_chunks::<2>();
        Ok(pairs
            .iter()
            .take(self.plant_count as usize * self.stride_modes as usize)
            .map(|p| [f32::from_bits(p[0]), f32::from_bits(p[1])])
            .collect())
    }

    /// Reads the bone buffer back: per bone `[prev rotation, prev pivot, cur rotation, cur pivot]`.
    ///
    /// # Errors
    ///
    /// [`RenderError`] when the readback fails.
    pub fn read_bones(&self, device: &RenderDevice) -> Result<Vec<[[f32; 4]; 4]>, RenderError> {
        let words = read_words(device, &self.bones_out)?;
        let (bones, _) = words.as_chunks::<16>();
        Ok(bones
            .iter()
            .take(self.total_bones as usize)
            .map(|b| {
                let v = |j: usize| [0, 1, 2, 3].map(|c| f32::from_bits(b[j * 4 + c]));
                [v(0), v(1), v(2), v(3)]
            })
            .collect())
    }
}

fn read_words(device: &RenderDevice, buffer: &wgpu::Buffer) -> Result<Vec<u32>, RenderError> {
    let d = &device.device;
    let size = buffer.size();
    let staging = d.create_buffer(&wgpu::BufferDescriptor {
        label: Some("foliage readback"),
        size,
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let mut encoder = d.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("foliage readback"),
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
    let (w, _) = bytes.as_chunks::<4>();
    Ok(w.iter().map(|b| u32::from_le_bytes(*b)).collect())
}

#[cfg(test)]
mod tests {
    use super::{ModalParams, decode_modal_pass_ms, timestamp_interval_ms};

    #[test]
    fn modal_params_bytes_are_the_twelve_words_in_member_order() {
        let p = ModalParams {
            counts: [1, 2, 3, 4],
            dims: [5, 6, 7, 8],
            flags: [9, 10, 11, 12],
        };
        let b = p.bytes();
        assert_eq!(b.len(), size_of::<ModalParams>());
        assert_eq!(b.len(), 48);
        let w: Vec<u32> = b
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_le_bytes(*c))
            .collect();
        assert_eq!(w, [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
        let rows = super::contract_rows();
        assert_eq!(rows.len(), 1);
    }

    fn pack_stamps(stamps: [u64; 4]) -> [u32; 8] {
        let mut out = [0u32; 8];
        for (i, t) in stamps.into_iter().enumerate() {
            out[2 * i] = t as u32;
            out[2 * i + 1] = (t >> 32) as u32;
        }
        out
    }

    #[test]
    fn timestamp_interval_ms_rejects_invalid_pairs_and_periods() {
        assert_eq!(timestamp_interval_ms(0, 0, 1.0, 16), None);
        assert_eq!(timestamp_interval_ms(0, 10, 1.0, 16), None);
        assert_eq!(timestamp_interval_ms(10, 0, 1.0, 16), None);
        assert_eq!(timestamp_interval_ms(20, 20, 1.0, 16), None);
        assert_eq!(timestamp_interval_ms(20, 10, 1.0, 16), None);
        assert_eq!(timestamp_interval_ms(100, 300, 0.0, 4), None);
        assert_eq!(timestamp_interval_ms(100, 300, -1.0, 4), None);
        assert_eq!(timestamp_interval_ms(100, 300, f64::NAN, 4), None);
        assert_eq!(timestamp_interval_ms(100, 300, f64::INFINITY, 4), None);
        assert_eq!(timestamp_interval_ms(100, 300, 2.0, 4), Some(0.0001));
        assert_eq!(timestamp_interval_ms(100, 300, 2.0, 0), Some(0.0004));
    }

    #[test]
    fn decode_modal_pass_ms_rejects_missing_equal_or_reversed_pairs() {
        assert_eq!(decode_modal_pass_ms(&[0; 7], 1.0, 1), None);
        assert_eq!(decode_modal_pass_ms(&pack_stamps([0, 0, 0, 0]), 1.0, 16), None);
        assert_eq!(
            decode_modal_pass_ms(&pack_stamps([0, 100, 200, 300]), 1.0, 1),
            None
        );
        assert_eq!(
            decode_modal_pass_ms(&pack_stamps([100, 0, 200, 300]), 1.0, 1),
            None
        );
        assert_eq!(
            decode_modal_pass_ms(&pack_stamps([100, 100, 200, 300]), 1.0, 1),
            None
        );
        assert_eq!(
            decode_modal_pass_ms(&pack_stamps([300, 100, 200, 300]), 1.0, 1),
            None
        );
        assert_eq!(
            decode_modal_pass_ms(&pack_stamps([100, 200, 0, 300]), 1.0, 1),
            None
        );
        assert_eq!(
            decode_modal_pass_ms(&pack_stamps([100, 200, 300, 0]), 1.0, 1),
            None
        );
        assert_eq!(
            decode_modal_pass_ms(&pack_stamps([100, 200, 300, 300]), 1.0, 1),
            None
        );
        assert_eq!(
            decode_modal_pass_ms(&pack_stamps([100, 200, 400, 300]), 1.0, 1),
            None
        );
        assert_eq!(
            decode_modal_pass_ms(&pack_stamps([100, 200, 300, 500]), 0.0, 1),
            None
        );

        let hi = 1u64 << 40;
        let words = pack_stamps([hi + 1_000, hi + 5_000, hi + 10_000, hi + 18_000]);
        let got = decode_modal_pass_ms(&words, 2.0, 4).expect("valid 64-bit timestamp pairs");
        assert!((got[0] - 0.002).abs() < 1e-12, "modal ms: {}", got[0]);
        assert!((got[1] - 0.004).abs() < 1e-12, "bones ms: {}", got[1]);
    }
}
