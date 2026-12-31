// SPDX-License-Identifier: MPL-2.0
//! Kinematic CPU obstacle upload and one-frame-late impulse return ring
//! (`docs/specs/146-gpu-physics.md` § 5, § 8; ADR-15690, ADR-16922).
//!
//! # One-frame-late contract
//!
//! Contacts between GPU dynamic bodies and uploaded CPU kinematic obstacles emit
//! `{ cpu_body, generation, impulse, point, frame }` records stamped with the producing
//! simulation frame `F`. Those records are NOT returned by `take_impulses` during frame `F` and
//! MUST NOT be applied to the CPU `World` during frame `F`:
//!
//! - While `completed_frames < F + 2` (i.e. inside producing frame `F`, before advancing to frame
//!   `F + 1`), `take_impulses` withholds frame `F`'s batch and [`apply_gpu_impulses`] rejects any
//!   record with `rec.frame + 2 > completed_frames` by returning [`GpuPhysicsError::ResultsNotReady`]
//!   without mutating the CPU `World`.
//! - Once the simulation advances by one step (`completed_frames >= F + 2`), frame `F`'s GPU
//!   staging buffer is read back into the ready ring, `take_impulses` returns the batch stamped
//!   with `frame == F`, and calling [`apply_gpu_impulses`] on a `Mode::Fast` world applies the
//!   linear and angular impulses to each generation-matching dynamic body.
//! - On any lockstep world (`Mode::Strict`, `regia_detsim`, or partner-game authoritative sim),
//!   [`apply_gpu_impulses`] always returns [`GpuPhysicsError::LockstepRefused`] before inspecting
//!   any record and writes nothing to `world`.
//! - Impulses live exclusively in the tier-1 coupling ring and never enter `regia_phys_core`
//!   snapshots, `StateHash`, or replays.

use std::collections::VecDeque;

use regia_phys_core::linalg::Vec3;
use regia_phys_core::{BodyId, BodyType, Mode, World};

use crate::error::GpuPhysicsError;
use crate::guard::WorldAuthority;
use crate::narrow_solve::{GpuImpulseRecord, SolverTimingSource};

/// Maximum number of completed frame impulse batches retained in [`ImpulseRing`] before oldest
/// unread batches are dropped to keep memory bounded.
pub const DEFAULT_IMPULSE_RING_FRAMES: usize = 8;

/// Byte stride of [`GpuObstacleUpload`] (6 × `vec4<f32>` = 96 bytes).
pub const OBSTACLE_UPLOAD_STRIDE: usize = 96;

/// One equal-and-opposite impulse record produced by a GPU dynamic body contacting a CPU-coupled
/// kinematic obstacle (spec 146 § 5, § 8).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CpuImpulse {
    /// Core `BodyId` of the CPU obstacle body.
    pub cpu_body: BodyId,
    /// Generation counter of the CPU obstacle body at upload time.
    pub generation: u32,
    /// Equal-and-opposite world-space linear impulse `[jx, jy, jz]` in N·s.
    pub impulse: [f32; 3],
    /// World-space contact application point `[px, py, pz]` in meters.
    pub point: [f32; 3],
    /// Simulation frame index that produced this impulse record.
    pub frame: u64,
}

impl CpuImpulse {
    /// Converts a raw 48-byte GPU [`GpuImpulseRecord`] into a typed [`CpuImpulse`].
    #[must_use]
    pub fn from_gpu_record(rec: GpuImpulseRecord) -> Option<Self> {
        if i32::try_from(rec.cpu_body).is_err() {
            return None;
        }
        Some(Self {
            cpu_body: BodyId::from_index(rec.cpu_body),
            generation: rec.generation,
            impulse: [rec.impulse[0], rec.impulse[1], rec.impulse[2]],
            point: [rec.point[0], rec.point[1], rec.point[2]],
            frame: rec.frame(),
        })
    }
}

/// One producing frame's batch of kinematic impulses returned by `take_impulses`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ImpulseBatch {
    /// Producing simulation frame index for all records in `impulses`.
    pub frame: u64,
    /// Impulses emitted during `frame` (empty when no frame is ready yet).
    pub impulses: Vec<CpuImpulse>,
    /// True if the GPU impulse ring reached capacity and truncated records during `frame`.
    pub overflow: bool,
}

/// Summary returned by CPU obstacle registration / upload calls.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ObstacleSyncReport {
    /// Number of CPU obstacles uploaded or refreshed in this call.
    pub uploaded: u32,
    /// Number of requested bodies skipped because they are already simulated by the GPU tier.
    pub skipped_gpu_owned: u32,
    /// Number of requested bodies dropped because they were dead or mismatched in generation.
    pub dropped_stale: u32,
    /// Total number of registered CPU obstacles after this sync.
    pub obstacle_count: u32,
}

/// Summary returned by [`apply_gpu_impulses`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ApplyImpulsesReport {
    /// Number of impulses applied to live, generation-matched dynamic CPU bodies.
    pub applied: u32,
    /// Number of impulses dropped due to body destruction or generation mismatch.
    pub dropped_stale: u32,
    /// Number of impulses skipped because the target CPU body is kinematic or static.
    pub skipped_non_dynamic: u32,
    /// Number of impulses dropped due to non-finite impulse or point coordinates.
    pub dropped_invalid: u32,
}

/// Cumulative coupling accounting counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CouplingStats {
    /// Total kinematic impulse records received into the ready ring across all frames.
    pub total_impulses_received: u64,
    /// Total impulses applied to CPU dynamic bodies via `apply_gpu_impulses`.
    pub total_impulses_applied: u64,
    /// Total impulses dropped due to generation mismatch.
    pub total_impulses_dropped_stale: u64,
    /// Total kinematic obstacle upload operations executed.
    pub obstacle_uploads: u64,
}

/// Timing breakdown for benchmarking 1,000 kinematic obstacle uploads plus impulse ring readback.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CouplingTimingReport {
    /// GPU compute-pass timestamp time for scattering kinematic obstacles into SoA buffers (ms).
    pub upload_gpu_ms: f32,
    /// Host staging write + GPU impulse ring readback elapsed time (ms).
    pub readback_ms: f32,
    /// Combined upload + readback time (`upload_gpu_ms + readback_ms`) in ms.
    pub total_ms: f32,
    /// Number of kinematic obstacles uploaded.
    pub obstacle_count: u32,
    /// Number of impulse records read back from the impulse ring.
    pub impulse_count: u32,
    /// Timing clock source for `upload_gpu_ms`.
    pub source: SolverTimingSource,
}

/// Bounded one-frame-late impulse ring buffer holding pending (producing-frame) and ready
/// (at least one frame old) impulse batches.
#[derive(Clone, Debug)]
pub struct ImpulseRing {
    max_frames: usize,
    pending: VecDeque<ImpulseBatch>,
    ready: VecDeque<ImpulseBatch>,
}

impl Default for ImpulseRing {
    fn default() -> Self {
        Self::with_capacity(DEFAULT_IMPULSE_RING_FRAMES)
    }
}

impl ImpulseRing {
    /// Create a ring retaining at most `max_frames` unread ready batches.
    #[must_use]
    pub fn with_capacity(max_frames: usize) -> Self {
        let cap = max_frames.max(1);
        Self {
            max_frames: cap,
            pending: VecDeque::with_capacity(cap),
            ready: VecDeque::with_capacity(cap),
        }
    }

    /// Stage a producing frame's batch into the pending queue; it becomes readable only once
    /// `current_completed_frames >= batch.frame + 2`.
    pub fn push_pending(&mut self, batch: ImpulseBatch) {
        if self.pending.len() >= self.max_frames {
            self.pending.pop_front();
        }
        self.pending.push_back(batch);
    }

    /// Insert an already-read-back batch directly into the ready queue (caller guarantees it is
    /// already at least one frame old).
    pub fn push_ready(&mut self, batch: ImpulseBatch) {
        if self.ready.len() >= self.max_frames {
            self.ready.pop_front();
        }
        self.ready.push_back(batch);
    }

    /// Promote all pending batches whose producing frame is now at least one frame old
    /// (`current_completed_frames >= batch.frame + 2`) into the ready queue.
    pub fn promote_ready(&mut self, current_completed_frames: u64) -> u64 {
        let mut promoted_records = 0u64;
        while let Some(front) = self.pending.front() {
            if current_completed_frames < front.frame.saturating_add(2) {
                break;
            }
            if let Some(batch) = self.pending.pop_front() {
                promoted_records += batch.impulses.len() as u64;
                self.push_ready(batch);
            }
        }
        promoted_records
    }

    /// Drain the oldest ready impulse batch, or return an empty batch if none is ready yet.
    pub fn take_next_ready(&mut self, current_completed_frames: u64) -> ImpulseBatch {
        let _ = self.promote_ready(current_completed_frames);
        if let Some(batch) = self.ready.pop_front() {
            batch
        } else {
            ImpulseBatch {
                frame: current_completed_frames.saturating_sub(1),
                impulses: Vec::new(),
                overflow: false,
            }
        }
    }

    /// Total impulse records currently waiting in the ready queue.
    #[must_use]
    pub fn ready_record_count(&self) -> usize {
        self.ready.iter().map(|b| b.impulses.len()).sum()
    }

    /// Total impulse records still in flight (not yet one frame old).
    #[must_use]
    pub fn pending_record_count(&self) -> usize {
        self.pending.iter().map(|b| b.impulses.len()).sum()
    }

    /// Clear all pending and ready batches.
    pub fn clear(&mut self) {
        self.pending.clear();
        self.ready.clear();
    }
}

/// Applies one-frame-late GPU kinematic impulses to a `Mode::Fast` core [`World`] (spec 146 § 5).
///
/// # Contract
///
/// 1. **Lockstep refusal:** If `authority.is_lockstep()` or `world.def().mode == Mode::Strict`,
///    returns [`GpuPhysicsError::LockstepRefused`] immediately without mutating `world`.
/// 2. **One-frame-late enforcement:** Every record in `records` must satisfy
///    `current_completed_frames >= record.frame + 2` (i.e. at least one simulation step has
///    completed after the step that produced the record). Calling `apply_gpu_impulses` inside the
///    producing step returns [`GpuPhysicsError::ResultsNotReady`] and leaves every CPU body
///    velocity unchanged.
/// 3. **Generation check:** Any record whose `(cpu_body, generation)` does not match
///    `world.body_generation(cpu_body)` is dropped without mutating `world`.
/// 4. **Dynamic application:** For each live, generation-matched dynamic body, applies the linear
///    impulse at center of mass and the corresponding world-space angular impulse
///    `I_world^-1 * ((point - com) × impulse)` respecting motion locks.
///
/// # Errors
///
/// Returns [`GpuPhysicsError::LockstepRefused`] on lockstep worlds or
/// [`GpuPhysicsError::ResultsNotReady`] when called inside a record's producing step.
pub fn apply_gpu_impulses(
    world: &mut World,
    authority: WorldAuthority,
    current_completed_frames: u64,
    records: &[CpuImpulse],
) -> Result<ApplyImpulsesReport, GpuPhysicsError> {
    if authority.is_lockstep() || world.def().mode == Mode::Strict {
        return Err(GpuPhysicsError::LockstepRefused);
    }
    for rec in records {
        if current_completed_frames < rec.frame.saturating_add(2) {
            return Err(GpuPhysicsError::ResultsNotReady);
        }
    }

    let mut report = ApplyImpulsesReport::default();
    for rec in records {
        if world.body_generation(rec.cpu_body) != Some(rec.generation) {
            report.dropped_stale += 1;
            continue;
        }
        let j = Vec3::new(rec.impulse[0], rec.impulse[1], rec.impulse[2]);
        let pt = Vec3::new(rec.point[0], rec.point[1], rec.point[2]);
        if !j.is_finite() || !pt.is_finite() {
            report.dropped_invalid += 1;
            continue;
        }
        if world.body_type(rec.cpu_body) != BodyType::Dynamic {
            report.skipped_non_dynamic += 1;
            continue;
        }

        world.apply_linear_impulse(rec.cpu_body, j);

        let r = pt - world.center_of_mass(rec.cpu_body);
        let angular_impulse = r.cross(j);
        let inv_i_w = world.inv_inertia_world(rec.cpu_body);
        let mut delta_w = inv_i_w.mul_v(angular_impulse);
        delta_w = world.motion_locks(rec.cpu_body).mask_angular(delta_w);
        if delta_w.is_finite() && delta_w.length_squared() > 0.0 {
            let next_w = world.angular_velocity(rec.cpu_body) + delta_w;
            if next_w.is_finite() {
                world.set_angular_velocity(rec.cpu_body, next_w);
            }
        }
        report.applied += 1;
    }
    Ok(report)
}

/// 96-byte GPU record for scattering one CPU kinematic obstacle update into dense SoA buffers.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct GpuObstacleUpload {
    /// `[com.x, com.y, com.z, f32::from_bits(gpu_slot)]`.
    pub pos_slot: [f32; 4],
    /// Unit quaternion `[x, y, z, w]`.
    pub orientation: [f32; 4],
    /// World linear velocity `[vx, vy, vz, 0.0]`.
    pub linear_velocity: [f32; 4],
    /// Body-frame angular velocity `[wx, wy, wz, 0.0]`.
    pub angular_velocity: [f32; 4],
    /// World AABB lower corner `[min_x, min_y, min_z, 0.0]`.
    pub aabb_min: [f32; 4],
    /// World AABB upper corner `[max_x, max_y, max_z, 0.0]`.
    pub aabb_max: [f32; 4],
}

const _: () = {
    assert!(core::mem::size_of::<GpuObstacleUpload>() == OBSTACLE_UPLOAD_STRIDE);
};

#[cfg(feature = "experimental_gpu_physics")]
pub(crate) mod gpu {
    use std::sync::mpsc;

    use regia_vfx::GpuTimer;

    use super::{CouplingTimingReport, CpuImpulse, GpuObstacleUpload, ImpulseBatch, OBSTACLE_UPLOAD_STRIDE};
    use crate::error::GpuPhysicsError;
    use crate::gpu::{GpuBodyBuffers, GpuPhysicsDevice};
    use crate::narrow_solve::gpu::GpuNarrowSolveBuffers;
    use crate::narrow_solve::{GpuImpulseRecord, IMPULSE_RECORD_STRIDE, SolverTimingSource};
    use crate::uniforms::ObstacleUploadParams;

    const WORKGROUP_SIZE: u32 = 64;

    struct ImpulseStagingSlot {
        meta: wgpu::Buffer,
        records: wgpu::Buffer,
        capacity: u32,
        in_flight_frame: Option<u64>,
    }

    /// Compiled GPU kinematic obstacle scatter pipeline and double-buffered one-frame-late
    /// impulse staging ring.
    pub(crate) struct GpuCouplingPipeline {
        upload_layout: wgpu::BindGroupLayout,
        upload_pipe: wgpu::ComputePipeline,
        params_buf: wgpu::Buffer,
        upload_buf: Option<wgpu::Buffer>,
        upload_capacity: u32,
        upload_bind: Option<wgpu::BindGroup>,
        bound_body_id: u64,
        staging_slots: [Option<ImpulseStagingSlot>; 2],
        timer: Option<GpuTimer>,
        timing: SolverTimingSource,
    }

    impl GpuCouplingPipeline {
        pub(crate) fn new(device: &GpuPhysicsDevice) -> Result<Self, GpuPhysicsError> {
            let wgpu_dev = &device.render_device().device;
            let scope = wgpu_dev.push_error_scope(wgpu::ErrorFilter::Validation);

            let shader = wgpu_dev.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("phys_gpu coupling upload"),
                source: wgpu::ShaderSource::Wgsl(include_str!("coupling_upload.wgsl").into()),
            });

            // 1 uniform + 8 storage buffers (WebGPU baseline limit).
            let upload_layout = wgpu_dev.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("phys_gpu coupling upload bgl"),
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
            let pipe_layout = wgpu_dev.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("phys_gpu coupling upload layout"),
                bind_group_layouts: &[Some(&upload_layout)],
                immediate_size: 0,
            });
            let upload_pipe = wgpu_dev.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some("phys_gpu coupling upload"),
                layout: Some(&pipe_layout),
                module: &shader,
                entry_point: Some("upload_kinematic_obstacles"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                cache: None,
            });
            GpuPhysicsDevice::validate_scope(scope)?;

            let params_buf = device.alloc_buffer(
                "phys_gpu coupling upload params",
                core::mem::size_of::<ObstacleUploadParams>() as u64,
                wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            );
            let timer = if wgpu_dev.features().contains(wgpu::Features::TIMESTAMP_QUERY) {
                GpuTimer::new(wgpu_dev, 2)
            } else {
                None
            };
            let timing = if timer.is_some() {
                SolverTimingSource::GpuTimestamp
            } else {
                SolverTimingSource::CpuElapsed
            };

            Ok(Self {
                upload_layout,
                upload_pipe,
                params_buf,
                upload_buf: None,
                upload_capacity: 0,
                upload_bind: None,
                bound_body_id: 0,
                staging_slots: [None, None],
                timer,
                timing,
            })
        }

        fn ensure_upload_bind(
            &mut self,
            device: &GpuPhysicsDevice,
            bodies: &GpuBodyBuffers,
            required: u32,
        ) -> Result<(), GpuPhysicsError> {
            let need = required.max(1);
            let need_bytes = u64::from(need) * (OBSTACLE_UPLOAD_STRIDE as u64);
            if need_bytes > device.storage_buffer_budget() {
                return Err(GpuPhysicsError::BodyCap);
            }
            let realloc = self.upload_buf.is_none() || self.upload_capacity < need;
            if realloc {
                let cap = need.next_power_of_two().max(64);
                let cap_bytes =
                    (u64::from(cap) * (OBSTACLE_UPLOAD_STRIDE as u64)).min(device.storage_buffer_budget());
                let actual_cap = (cap_bytes / (OBSTACLE_UPLOAD_STRIDE as u64)) as u32;
                if actual_cap < need {
                    return Err(GpuPhysicsError::BodyCap);
                }
                let buf = device.alloc_buffer(
                    "phys_gpu coupling uploads",
                    u64::from(actual_cap) * (OBSTACLE_UPLOAD_STRIDE as u64),
                    wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                );
                self.upload_buf = Some(buf);
                self.upload_capacity = actual_cap;
                self.upload_bind = None;
            }
            if self.upload_bind.is_none() || self.bound_body_id != bodies.buffer_id() {
                let Some(upload_buf) = self.upload_buf.as_ref() else {
                    return Err(GpuPhysicsError::ComputeUnavailable);
                };
                let bg = device
                    .render_device()
                    .device
                    .create_bind_group(&wgpu::BindGroupDescriptor {
                        label: Some("phys_gpu coupling upload bg"),
                        layout: &self.upload_layout,
                        entries: &[
                            bind(0, &self.params_buf),
                            bind(1, upload_buf),
                            bind(2, bodies.position()),
                            bind(3, bodies.orientation()),
                            bind(4, bodies.linear_velocity()),
                            bind(5, bodies.angular_velocity()),
                            bind(6, bodies.inv_mass_inertia()),
                            bind(7, bodies.flags()),
                            bind(8, bodies.aabb()),
                        ],
                    });
                self.upload_bind = Some(bg);
                self.bound_body_id = bodies.buffer_id();
            }
            Ok(())
        }

        fn ensure_staging_slot(
            &mut self,
            device: &GpuPhysicsDevice,
            slot_idx: usize,
            max_impulses: u32,
        ) -> Result<&mut ImpulseStagingSlot, GpuPhysicsError> {
            let cap = max_impulses.max(64);
            let needs_alloc = match self.staging_slots[slot_idx].as_ref() {
                None => true,
                Some(s) => s.capacity < cap,
            };
            if needs_alloc {
                let usage = wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST;
                let meta = device.alloc_buffer("phys_gpu impulse meta staging", 16, usage);
                let records = device.alloc_buffer(
                    "phys_gpu impulse records staging",
                    u64::from(cap) * (IMPULSE_RECORD_STRIDE as u64),
                    usage,
                );
                self.staging_slots[slot_idx] = Some(ImpulseStagingSlot {
                    meta,
                    records,
                    capacity: cap,
                    in_flight_frame: None,
                });
            }
            self.staging_slots[slot_idx]
                .as_mut()
                .ok_or(GpuPhysicsError::ComputeUnavailable)
        }

        /// Scatters updated CPU obstacle records directly into GPU SoA buffers.
        pub(crate) fn upload_obstacles(
            &mut self,
            device: &GpuPhysicsDevice,
            bodies: &GpuBodyBuffers,
            active_bodies: u32,
            uploads: &[GpuObstacleUpload],
        ) -> Result<(), GpuPhysicsError> {
            if uploads.is_empty() {
                return Ok(());
            }
            let _span =
                tracing::trace_span!("phys_gpu.upload_kinematic_obstacles", obstacles = uploads.len())
                    .entered();
            let count = u32::try_from(uploads.len()).map_err(|_| GpuPhysicsError::BodyCap)?;
            self.ensure_upload_bind(device, bodies, count)?;
            let (Some(upload_buf), Some(upload_bind)) = (self.upload_buf.as_ref(), self.upload_bind.as_ref())
            else {
                return Err(GpuPhysicsError::ComputeUnavailable);
            };
            let params = ObstacleUploadParams {
                upload_count: count,
                body_count: active_bodies,
                _pad0: 0,
                _pad1: 0,
            };
            let queue = &device.render_device().queue;
            queue.write_buffer(&self.params_buf, 0, bytemuck::bytes_of(&params));
            queue.write_buffer(upload_buf, 0, bytemuck::cast_slice(uploads));

            let mut encoder =
                device
                    .render_device()
                    .device
                    .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                        label: Some("phys_gpu coupling upload encoder"),
                    });
            {
                let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                    label: Some("phys_gpu upload_kinematic_obstacles"),
                    timestamp_writes: None,
                });
                pass.set_pipeline(&self.upload_pipe);
                pass.set_bind_group(0, upload_bind, &[]);
                pass.dispatch_workgroups(count.div_ceil(WORKGROUP_SIZE).max(1), 1, 1);
            }
            device.submit_encoder(encoder)
        }

        /// Copies the producing frame's GPU impulse metadata and records into one of the two
        /// persistent staging slots without mapping or blocking during the producing frame.
        pub(crate) fn enqueue_impulse_copy(
            &mut self,
            device: &GpuPhysicsDevice,
            ns: &GpuNarrowSolveBuffers,
            producing_frame: u64,
        ) -> Result<(), GpuPhysicsError> {
            let slot_idx = (producing_frame as usize) & 1;
            let cap = ns.max_impulses_capacity();
            let slot = self.ensure_staging_slot(device, slot_idx, cap)?;
            let records_bytes = u64::from(cap) * (IMPULSE_RECORD_STRIDE as u64);

            let mut encoder =
                device
                    .render_device()
                    .device
                    .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                        label: Some("phys_gpu impulse ring copy"),
                    });
            encoder.copy_buffer_to_buffer(ns.impulse_meta(), 0, &slot.meta, 0, 16);
            encoder.copy_buffer_to_buffer(ns.impulse_records(), 0, &slot.records, 0, records_bytes);
            device.render_device().queue.submit([encoder.finish()]);
            slot.in_flight_frame = Some(producing_frame);
            Ok(())
        }

        /// Maps and drains any in-flight impulse staging slot that is now at least one frame old
        /// (`current_completed_frames >= frame + 2`).
        pub(crate) fn drain_ready_impulses(
            &mut self,
            device: &GpuPhysicsDevice,
            current_completed_frames: u64,
        ) -> Result<Vec<ImpulseBatch>, GpuPhysicsError> {
            let mut ready_slots = Vec::new();
            for (idx, maybe_slot) in self.staging_slots.iter().enumerate() {
                if let Some(slot) = maybe_slot
                    && let Some(frame) = slot.in_flight_frame
                    && current_completed_frames >= frame.saturating_add(2)
                {
                    ready_slots.push((frame, idx));
                }
            }
            ready_slots.sort_by_key(|&(frame, _)| frame);

            let mut out = Vec::with_capacity(ready_slots.len());
            let wgpu_dev = &device.render_device().device;
            for (frame, idx) in ready_slots {
                let Some(slot) = self.staging_slots[idx].as_mut() else {
                    continue;
                };
                let (impulses, overflow) = read_staging_slot(wgpu_dev, slot)?;
                slot.in_flight_frame = None;
                out.push(ImpulseBatch {
                    frame,
                    impulses,
                    overflow,
                });
            }
            Ok(out)
        }

        /// Benchmarks scattering `uploads` into GPU SoA buffers (GPU compute-pass timestamps)
        /// plus copying and reading back the impulse ring on a persistent staging buffer.
        pub(crate) fn bench_upload_and_readback(
            &mut self,
            device: &GpuPhysicsDevice,
            bodies: &GpuBodyBuffers,
            ns: &GpuNarrowSolveBuffers,
            active_bodies: u32,
            uploads: &[GpuObstacleUpload],
        ) -> Result<CouplingTimingReport, GpuPhysicsError> {
            let count = u32::try_from(uploads.len()).map_err(|_| GpuPhysicsError::BodyCap)?;
            if count > 0 {
                self.ensure_upload_bind(device, bodies, count)?;
            }
            let cap = ns.max_impulses_capacity();
            let _ = self.ensure_staging_slot(device, 0, cap)?;

            let wgpu_dev = &device.render_device().device;
            let queue = &device.render_device().queue;

            let t_host_start = std::time::Instant::now();
            if count > 0 {
                let Some(upload_buf) = self.upload_buf.as_ref() else {
                    return Err(GpuPhysicsError::ComputeUnavailable);
                };
                let params = ObstacleUploadParams {
                    upload_count: count,
                    body_count: active_bodies,
                    _pad0: 0,
                    _pad1: 0,
                };
                queue.write_buffer(&self.params_buf, 0, bytemuck::bytes_of(&params));
                queue.write_buffer(upload_buf, 0, bytemuck::cast_slice(uploads));
            }
            let host_write_ms = t_host_start.elapsed().as_secs_f32() * 1_000.0;

            let mut encoder = wgpu_dev.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("phys_gpu coupling bench"),
            });
            let t_gpu_wall = std::time::Instant::now();
            if count > 0 {
                let Some(upload_bind) = self.upload_bind.as_ref() else {
                    return Err(GpuPhysicsError::ComputeUnavailable);
                };
                let ts_writes = self.timer.as_ref().map(|t| wgpu::ComputePassTimestampWrites {
                    query_set: t.query_set(),
                    beginning_of_pass_write_index: Some(0),
                    end_of_pass_write_index: Some(1),
                });
                let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                    label: Some("phys_gpu upload_kinematic_obstacles bench"),
                    timestamp_writes: ts_writes,
                });
                pass.set_pipeline(&self.upload_pipe);
                pass.set_bind_group(0, upload_bind, &[]);
                pass.dispatch_workgroups(count.div_ceil(WORKGROUP_SIZE).max(1), 1, 1);
            }
            let Some(slot) = self.staging_slots[0].as_ref() else {
                return Err(GpuPhysicsError::ComputeUnavailable);
            };
            let records_bytes = u64::from(cap) * (IMPULSE_RECORD_STRIDE as u64);
            encoder.copy_buffer_to_buffer(ns.impulse_meta(), 0, &slot.meta, 0, 16);
            encoder.copy_buffer_to_buffer(ns.impulse_records(), 0, &slot.records, 0, records_bytes);
            if count > 0
                && let Some(timer) = self.timer.as_ref()
            {
                timer.resolve(&mut encoder, 2);
            }

            let t_rb = std::time::Instant::now();
            device.submit_encoder(encoder)?;
            let gpu_wall_ms = t_gpu_wall.elapsed().as_secs_f32() * 1_000.0;

            let Some(slot) = self.staging_slots[0].as_ref() else {
                return Err(GpuPhysicsError::ComputeUnavailable);
            };
            let (impulses, _overflow) = read_staging_slot(wgpu_dev, slot)?;
            let readback_ms = host_write_ms + t_rb.elapsed().as_secs_f32() * 1_000.0;

            let upload_gpu_ms = if count == 0 {
                0.0
            } else if let Some(timer) = self.timer.as_ref() {
                let ms = timer
                    .read_ms(wgpu_dev, queue)
                    .ok_or(GpuPhysicsError::ComputeUnavailable)?;
                ms.first().copied().unwrap_or(gpu_wall_ms)
            } else {
                gpu_wall_ms
            };

            Ok(CouplingTimingReport {
                upload_gpu_ms,
                readback_ms,
                total_ms: upload_gpu_ms + readback_ms,
                obstacle_count: count,
                impulse_count: u32::try_from(impulses.len()).unwrap_or(u32::MAX),
                source: self.timing,
            })
        }
    }

    fn read_staging_slot(
        wgpu_dev: &wgpu::Device,
        slot: &ImpulseStagingSlot,
    ) -> Result<(Vec<CpuImpulse>, bool), GpuPhysicsError> {
        let (tx_m, rx_m) = mpsc::channel();
        slot.meta.slice(..16).map_async(wgpu::MapMode::Read, move |res| {
            let _ = tx_m.send(res);
        });
        wgpu_dev
            .poll(wgpu::PollType::wait_indefinitely())
            .map_err(|_| GpuPhysicsError::ComputeUnavailable)?;
        match rx_m.recv() {
            Ok(Ok(())) => {}
            Ok(Err(_)) | Err(_) => return Err(GpuPhysicsError::ComputeUnavailable),
        }
        let meta_words: [u32; 4] = {
            let mapped = slot
                .meta
                .slice(..16)
                .get_mapped_range()
                .map_err(|_| GpuPhysicsError::ComputeUnavailable)?;
            let mut out = [0u32; 4];
            bytemuck::cast_slice_mut(&mut out).copy_from_slice(&mapped);
            out
        };
        slot.meta.unmap();

        let raw_count = meta_words[0];
        let overflow = meta_words[1] != 0;
        let active = raw_count.min(slot.capacity);
        if active == 0 {
            return Ok((Vec::new(), overflow));
        }

        let byte_len = u64::from(active) * (IMPULSE_RECORD_STRIDE as u64);
        let (tx_r, rx_r) = mpsc::channel();
        slot.records
            .slice(..byte_len)
            .map_async(wgpu::MapMode::Read, move |res| {
                let _ = tx_r.send(res);
            });
        wgpu_dev
            .poll(wgpu::PollType::wait_indefinitely())
            .map_err(|_| GpuPhysicsError::ComputeUnavailable)?;
        match rx_r.recv() {
            Ok(Ok(())) => {}
            Ok(Err(_)) | Err(_) => return Err(GpuPhysicsError::ComputeUnavailable),
        }
        let raw_records: Vec<GpuImpulseRecord> = {
            let mapped = slot
                .records
                .slice(..byte_len)
                .get_mapped_range()
                .map_err(|_| GpuPhysicsError::ComputeUnavailable)?;
            let mut recs = vec![GpuImpulseRecord::default(); active as usize];
            bytemuck::cast_slice_mut(&mut recs).copy_from_slice(&mapped);
            recs
        };
        slot.records.unmap();

        let impulses = raw_records
            .into_iter()
            .filter_map(CpuImpulse::from_gpu_record)
            .collect();
        Ok((impulses, overflow))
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
}
