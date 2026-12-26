// SPDX-License-Identifier: MPL-2.0
//! High-level tier-1 GPU physics coordinator enforcing lockstep refusal, platform picking,
//! next-frame mode switching, CPU fallback, zero-readback pose binding, body tagging, upload,
//! integration, sleep, and buffer-allocation accounting (spec 146 §§ 1, 3, 4, 7, 8).

#[cfg(feature = "experimental_gpu_physics")]
use std::sync::atomic::Ordering;

#[cfg(feature = "experimental_gpu_physics")]
use regia_phys_core::constants::TIME_TO_SLEEP;
use regia_phys_core::{BodyId, Mode, World};
#[cfg(feature = "experimental_gpu_physics")]
use regia_render::{PoseDrawConfig, PoseInstancedHandle, PoseInstancedSource};

#[cfg(feature = "experimental_gpu_physics")]
use crate::broadphase::gpu::{
    BroadphaseDispatchParams, GpuBroadphaseBuffers, GpuBroadphasePipeline, GpuStaticBvhBuffers,
};
#[cfg(feature = "experimental_gpu_physics")]
use crate::broadphase::oracle::center_bounds_from_positions;
use crate::broadphase::static_bvh::StaticBvhHostData;
#[cfg(feature = "experimental_gpu_physics")]
use crate::broadphase::static_bvh::StaticUploadReport;
#[cfg(feature = "experimental_gpu_physics")]
use crate::broadphase::{BroadphaseConfig, BroadphaseResult, BroadphaseStepOutput};
use crate::error::GpuPhysicsError;
use crate::fallback::{
    FrameStepOutcome, TierFrameStats, count_awake_tagged, disable_tagged_in_world, enable_tagged_in_world,
    step_cpu_fallback,
};
#[cfg(feature = "experimental_gpu_physics")]
use crate::gpu::{CoreStepTimes, GpuBodyBuffers, GpuPhysicsDevice, SoaReadback};
use crate::guard::{
    GpuPhysicsMode, GpuPhysicsStatus, PickerConfig, RequestedMode, SOLVER_NAME, WorldAuthority,
};
use crate::layout::{SLEEP_STATE_AWAKE, SoaHostBuffers, SyncReport};
use crate::narrow_solve::GpuStaticPrim;
#[cfg(feature = "experimental_gpu_physics")]
use crate::narrow_solve::gpu::{
    FullFrameDispatchParams, FullFrameGpuTargets, GpuNarrowSolveBuffers, GpuNarrowSolvePipeline,
    GpuStaticPrimBuffers, NarrowSolveDispatchParams,
};
#[cfg(feature = "experimental_gpu_physics")]
use crate::narrow_solve::{
    FullFrameTimes, NarrowSolveReadback, NarrowSolveStageTimes, SolverConfig, build_static_primitives,
};
#[cfg(feature = "experimental_gpu_physics")]
use crate::oracle::IntegrateStepParams;
use crate::picker::{
    AdapterProbe, GpuPhysicsConfig, GpuPhysicsPlatform, PickerDecision, PlatformPickerTable,
    ShaderPipelineVariant, evaluate_picker,
};
#[cfg(feature = "experimental_gpu_physics")]
use crate::render_bridge::{bind_gpu_poses_to_handle, pose_source_from_gpu_buffers};

/// Coordinates the non-authoritative tier-1 GPU physics state for a single physics world.
pub struct GpuPhysicsTier {
    authority: WorldAuthority,
    picker_table: PlatformPickerTable,
    config: GpuPhysicsConfig,
    probe: Option<AdapterProbe>,
    picker: PickerConfig,
    platform: GpuPhysicsPlatform,
    pipeline_variant: ShaderPipelineVariant,
    subgroup_fast_path_eligible: bool,
    requested_mode: RequestedMode,
    effective_mode: GpuPhysicsMode,
    reason: &'static str,
    frame_in_progress: bool,
    pending_mode: Option<(RequestedMode, GpuPhysicsMode, &'static str)>,
    gpu_owns_bodies: bool,
    stats: TierFrameStats,
    host: SoaHostBuffers,
    static_bvh_host: StaticBvhHostData,
    static_prims_host: Vec<GpuStaticPrim>,
    static_dirty: bool,
    frame_counter: u64,
    #[cfg(feature = "experimental_gpu_physics")]
    device: Option<GpuPhysicsDevice>,
    #[cfg(feature = "experimental_gpu_physics")]
    gpu_buffers: Option<GpuBodyBuffers>,
    #[cfg(feature = "experimental_gpu_physics")]
    gpu_dirty: bool,
    #[cfg(feature = "experimental_gpu_physics")]
    broadphase_pipe: Option<GpuBroadphasePipeline>,
    #[cfg(feature = "experimental_gpu_physics")]
    broadphase_buffers: Option<GpuBroadphaseBuffers>,
    #[cfg(feature = "experimental_gpu_physics")]
    static_bvh_gpu: Option<GpuStaticBvhBuffers>,
    #[cfg(feature = "experimental_gpu_physics")]
    narrow_solve_pipe: Option<GpuNarrowSolvePipeline>,
    #[cfg(feature = "experimental_gpu_physics")]
    narrow_solve_buffers: Option<GpuNarrowSolveBuffers>,
    #[cfg(feature = "experimental_gpu_physics")]
    static_prim_gpu: Option<GpuStaticPrimBuffers>,
    #[cfg(feature = "experimental_gpu_physics")]
    static_prims_dirty: bool,
}

impl GpuPhysicsTier {
    /// Create a tier-1 coordinator with no GPU device attached (CPU fallback or lockstep off).
    #[must_use]
    pub fn with_no_compute(authority: WorldAuthority, picker: PickerConfig) -> Self {
        let config = GpuPhysicsConfig {
            mode: RequestedMode::Auto,
            body_cap_override: Some(picker.body_cap),
            substeps_override: Some(picker.substeps),
            max_gs_colors_override: Some(picker.max_gs_colors),
            ..GpuPhysicsConfig::default()
        };
        Self::with_config_no_compute(authority, PlatformPickerTable::default_table(), config, None)
    }

    /// Create a tier-1 coordinator with an explicit picker table, config overrides, and optional
    /// synthetic adapter probe (without opening a GPU compute device).
    #[must_use]
    pub fn with_config_no_compute(
        authority: WorldAuthority,
        picker_table: PlatformPickerTable,
        config: GpuPhysicsConfig,
        probe: Option<AdapterProbe>,
    ) -> Self {
        let effective_config = GpuPhysicsConfig {
            mode: if config.mode == RequestedMode::Gpu {
                RequestedMode::Auto
            } else {
                config.mode
            },
            ..config
        };
        let decision = evaluate_picker(authority, probe.as_ref(), &picker_table, &effective_config)
            .unwrap_or(PickerDecision {
                platform: GpuPhysicsPlatform::Unknown,
                mode: if authority.is_lockstep() {
                    GpuPhysicsMode::Off
                } else {
                    GpuPhysicsMode::Cpu
                },
                reason: if authority.is_lockstep() {
                    crate::guard::REASON_LOCKSTEP_REFUSED
                } else {
                    crate::guard::REASON_COMPUTE_UNAVAILABLE
                },
                picker_config: PickerConfig {
                    body_cap: if authority.is_lockstep() {
                        0
                    } else {
                        config
                            .body_cap_override
                            .unwrap_or(PickerConfig::discrete_default().body_cap)
                    },
                    substeps: config
                        .substeps_override
                        .unwrap_or(PickerConfig::discrete_default().substeps),
                    max_gs_colors: config
                        .max_gs_colors_override
                        .unwrap_or(PickerConfig::discrete_default().max_gs_colors),
                },
                pipeline_variant: ShaderPipelineVariant::Baseline,
                subgroup_fast_path_eligible: false,
            });
        // Without a live compute device, auto never enters GPU mode even if a synthetic probe
        // reported compute capability.
        let (effective_mode, reason) = if authority.is_lockstep() {
            (GpuPhysicsMode::Off, crate::guard::REASON_LOCKSTEP_REFUSED)
        } else if decision.mode == GpuPhysicsMode::Gpu {
            (GpuPhysicsMode::Cpu, crate::guard::REASON_COMPUTE_UNAVAILABLE)
        } else {
            (decision.mode, decision.reason)
        };
        Self {
            authority,
            picker_table,
            config: effective_config,
            probe,
            picker: decision.picker_config,
            platform: decision.platform,
            pipeline_variant: decision.pipeline_variant,
            subgroup_fast_path_eligible: decision.subgroup_fast_path_eligible,
            requested_mode: effective_config.mode,
            effective_mode,
            reason,
            frame_in_progress: false,
            pending_mode: None,
            gpu_owns_bodies: false,
            stats: TierFrameStats::default(),
            host: SoaHostBuffers::default(),
            static_bvh_host: StaticBvhHostData::default(),
            static_prims_host: Vec::new(),
            static_dirty: false,
            frame_counter: 0,
            #[cfg(feature = "experimental_gpu_physics")]
            device: None,
            #[cfg(feature = "experimental_gpu_physics")]
            gpu_buffers: None,
            #[cfg(feature = "experimental_gpu_physics")]
            gpu_dirty: false,
            #[cfg(feature = "experimental_gpu_physics")]
            broadphase_pipe: None,
            #[cfg(feature = "experimental_gpu_physics")]
            broadphase_buffers: None,
            #[cfg(feature = "experimental_gpu_physics")]
            static_bvh_gpu: None,
            #[cfg(feature = "experimental_gpu_physics")]
            narrow_solve_pipe: None,
            #[cfg(feature = "experimental_gpu_physics")]
            narrow_solve_buffers: None,
            #[cfg(feature = "experimental_gpu_physics")]
            static_prim_gpu: None,
            #[cfg(feature = "experimental_gpu_physics")]
            static_prims_dirty: false,
        }
    }

    /// Create a tier-1 coordinator attached to an opened compute device using the default platform
    /// picker table.
    ///
    /// On a lockstep world, the device is dropped immediately and no GPU buffer is ever allocated.
    #[cfg(feature = "experimental_gpu_physics")]
    #[must_use]
    pub fn with_gpu_device(
        authority: WorldAuthority,
        picker: PickerConfig,
        device: GpuPhysicsDevice,
    ) -> Self {
        let config = GpuPhysicsConfig {
            mode: RequestedMode::Auto,
            body_cap_override: Some(picker.body_cap),
            substeps_override: Some(picker.substeps),
            max_gs_colors_override: Some(picker.max_gs_colors),
            ..GpuPhysicsConfig::default()
        };
        Self::with_config_and_device(authority, PlatformPickerTable::default_table(), config, device)
    }

    /// Create a tier-1 coordinator attached to an opened compute device with an explicit platform
    /// picker table and config overrides.
    ///
    /// On a lockstep world, the device is dropped immediately and no GPU buffer is ever allocated.
    #[cfg(feature = "experimental_gpu_physics")]
    #[must_use]
    pub fn with_config_and_device(
        authority: WorldAuthority,
        picker_table: PlatformPickerTable,
        config: GpuPhysicsConfig,
        device: GpuPhysicsDevice,
    ) -> Self {
        if authority.is_lockstep() {
            return Self::with_config_no_compute(authority, picker_table, config, None);
        }
        let probe = device.adapter_probe().clone();
        let decision =
            evaluate_picker(authority, Some(&probe), &picker_table, &config).unwrap_or_else(|_| {
                let fallback_cfg = GpuPhysicsConfig {
                    mode: RequestedMode::Auto,
                    ..config
                };
                evaluate_picker(authority, Some(&probe), &picker_table, &fallback_cfg).unwrap_or(
                    PickerDecision {
                        platform: GpuPhysicsPlatform::Unknown,
                        mode: GpuPhysicsMode::Cpu,
                        reason: crate::guard::REASON_COMPUTE_UNAVAILABLE,
                        picker_config: PickerConfig::discrete_default(),
                        pipeline_variant: ShaderPipelineVariant::Baseline,
                        subgroup_fast_path_eligible: false,
                    },
                )
            });
        let bound_variant = device.bound_pipeline_variant();
        let pipeline_variant = match (decision.pipeline_variant, bound_variant) {
            (ShaderPipelineVariant::Subgroup, ShaderPipelineVariant::Subgroup) => {
                ShaderPipelineVariant::Subgroup
            }
            _ => ShaderPipelineVariant::Baseline,
        };
        Self {
            authority,
            picker_table,
            config,
            probe: Some(probe),
            picker: decision.picker_config,
            platform: decision.platform,
            pipeline_variant,
            subgroup_fast_path_eligible: decision.subgroup_fast_path_eligible,
            requested_mode: config.mode,
            effective_mode: decision.mode,
            reason: decision.reason,
            frame_in_progress: false,
            pending_mode: None,
            gpu_owns_bodies: false,
            stats: TierFrameStats::default(),
            host: SoaHostBuffers::default(),
            static_bvh_host: StaticBvhHostData::default(),
            static_prims_host: Vec::new(),
            static_dirty: false,
            frame_counter: 0,
            device: Some(device),
            gpu_buffers: None,
            gpu_dirty: false,
            broadphase_pipe: None,
            broadphase_buffers: None,
            static_bvh_gpu: None,
            narrow_solve_pipe: None,
            narrow_solve_buffers: None,
            static_prim_gpu: None,
            static_prims_dirty: false,
        }
    }

    /// Authority classification of the bound world.
    #[must_use]
    pub const fn authority(&self) -> WorldAuthority {
        self.authority
    }

    /// Picker configuration (including `substeps`, `max_gs_colors`, and `body_cap`).
    #[must_use]
    pub const fn picker(&self) -> PickerConfig {
        self.picker
    }

    /// Classified platform row used by the picker.
    #[must_use]
    pub const fn platform(&self) -> GpuPhysicsPlatform {
        self.platform
    }

    /// Bound shader pipeline permutation (`Baseline` or optional `Subgroup`).
    #[must_use]
    pub const fn pipeline_variant(&self) -> ShaderPipelineVariant {
        self.pipeline_variant
    }

    /// Current picker decision snapshot.
    #[must_use]
    pub fn picker_decision(&self) -> PickerDecision {
        PickerDecision {
            platform: self.platform,
            mode: self.effective_mode,
            reason: self.reason,
            picker_config: self.picker,
            pipeline_variant: self.pipeline_variant,
            subgroup_fast_path_eligible: self.subgroup_fast_path_eligible,
        }
    }

    /// Active user configuration overrides.
    #[must_use]
    pub const fn config(&self) -> GpuPhysicsConfig {
        self.config
    }

    /// Read-only access to the platform picker table.
    #[must_use]
    pub const fn picker_table(&self) -> &PlatformPickerTable {
        &self.picker_table
    }

    /// Mutable access to the platform picker table (for recording measured platform timings).
    pub fn picker_table_mut(&mut self) -> &mut PlatformPickerTable {
        &mut self.picker_table
    }

    /// Most recent requested mode (`auto`, `gpu`, or `cpu`).
    #[must_use]
    pub const fn requested_mode(&self) -> RequestedMode {
        self.requested_mode
    }

    /// Queued mode switch that will take effect at the start of the next frame, if any.
    #[must_use]
    pub fn pending_mode(&self) -> Option<GpuPhysicsMode> {
        self.pending_mode.map(|(_, mode, _)| mode)
    }

    /// Number of occupied dense body slots (`u32::MAX` / untagged slots excluded).
    #[must_use]
    pub fn occupied_slot_count(&self) -> u32 {
        u32::try_from(self.host.len()).unwrap_or(u32::MAX)
    }

    /// Counts how many tagged live bodies are currently awake in `world`'s CPU awake set.
    #[must_use]
    pub fn cpu_awake_count_for_tagged(&self, world: &World) -> usize {
        count_awake_tagged(&self.host, world)
    }

    /// Cumulative frame execution and readback counters.
    #[must_use]
    pub fn frame_stats(&self) -> TierFrameStats {
        let mut stats = self.stats;
        stats.pose_readback_copies = self.pose_readback_copies();
        stats
    }

    /// CPU-side SoA mirror and side table.
    #[must_use]
    pub const fn host(&self) -> &SoaHostBuffers {
        &self.host
    }

    /// Mutable access to the CPU-side SoA mirror.
    pub fn host_mut(&mut self) -> &mut SoaHostBuffers {
        &mut self.host
    }

    /// Total GPU buffers created through this tier. Always `0` on lockstep worlds.
    #[must_use]
    pub fn buffer_creations(&self) -> u64 {
        #[cfg(feature = "experimental_gpu_physics")]
        {
            self.device
                .as_ref()
                .map_or(0, |d| d.buffer_creation_counter().load(Ordering::Relaxed))
        }
        #[cfg(not(feature = "experimental_gpu_physics"))]
        {
            0
        }
    }

    /// Total GPU→CPU pose/SoA readback staging copies performed by this tier's device.
    #[must_use]
    pub fn pose_readback_copies(&self) -> u64 {
        #[cfg(feature = "experimental_gpu_physics")]
        {
            self.device
                .as_ref()
                .map_or(0, GpuPhysicsDevice::pose_readback_copies)
        }
        #[cfg(not(feature = "experimental_gpu_physics"))]
        {
            0
        }
    }

    /// Adapter description line if a GPU device is attached.
    #[cfg(feature = "experimental_gpu_physics")]
    #[must_use]
    pub fn adapter_line(&self) -> Option<String> {
        self.device.as_ref().map(GpuPhysicsDevice::adapter_line)
    }

    /// Current effective body cap clamped by the device storage-buffer budget.
    #[must_use]
    pub fn effective_body_cap(&self) -> u32 {
        if self.authority.is_lockstep() {
            return 0;
        }
        #[cfg(feature = "experimental_gpu_physics")]
        {
            self.device.as_ref().map_or(self.picker.body_cap, |dev| {
                self.picker.body_cap.min(dev.max_bodies_cap())
            })
        }
        #[cfg(not(feature = "experimental_gpu_physics"))]
        {
            self.picker.body_cap
        }
    }

    /// Current effective convex vertex heap cap.
    #[must_use]
    pub fn effective_convex_vertex_cap(&self) -> u32 {
        if self.authority.is_lockstep() {
            return 0;
        }
        #[cfg(feature = "experimental_gpu_physics")]
        {
            self.device
                .as_ref()
                .map_or(u32::MAX, GpuPhysicsDevice::max_convex_vertices_cap)
        }
        #[cfg(not(feature = "experimental_gpu_physics"))]
        {
            u32::MAX
        }
    }

    /// Current status snapshot for `gpu_physics.status`. Never errors on a lockstep world.
    #[must_use]
    pub fn status(&self, world: &World) -> GpuPhysicsStatus {
        if self.is_lockstep_for(world) {
            return GpuPhysicsStatus::lockstep_refused();
        }
        GpuPhysicsStatus {
            mode: self.effective_mode,
            reason: self.reason,
            body_cap: self.effective_body_cap(),
            solver: SOLVER_NAME,
        }
    }

    /// Replaces picker configuration overrides and re-evaluates the platform picker.
    ///
    /// If called while a frame is in progress, any mode change takes effect on the next frame.
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::LockstepRefused`] on a lockstep world, or
    /// [`GpuPhysicsError::ComputeUnavailable`] when forcing `gpu` without a compute device.
    pub fn set_config(
        &mut self,
        world: &World,
        config: GpuPhysicsConfig,
    ) -> Result<GpuPhysicsStatus, GpuPhysicsError> {
        self.check_lockstep(world)?;
        let decision = self.evaluate_for_config(&config)?;
        self.config = config;
        self.picker = decision.picker_config;
        self.platform = decision.platform;
        self.subgroup_fast_path_eligible = decision.subgroup_fast_path_eligible;
        self.pipeline_variant = self.clamped_pipeline_variant(decision.pipeline_variant);
        self.apply_mode_decision(config.mode, decision.mode, decision.reason);
        Ok(self.status(world))
    }

    /// Switch execution mode (`auto`, `gpu`, or `cpu`).
    ///
    /// When called during an active frame (between [`Self::begin_frame`] and [`Self::end_frame`]),
    /// the current frame finishes on the old path and the switch takes effect on the next frame.
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::LockstepRefused`] on a lockstep world, or
    /// [`GpuPhysicsError::ComputeUnavailable`] when forcing `gpu` without a compute device.
    pub fn set_mode(
        &mut self,
        world: &World,
        requested: RequestedMode,
    ) -> Result<GpuPhysicsStatus, GpuPhysicsError> {
        self.check_lockstep(world)?;
        let candidate_cfg = GpuPhysicsConfig {
            mode: requested,
            ..self.config
        };
        let decision = self.evaluate_for_config(&candidate_cfg)?;
        self.config.mode = requested;
        self.apply_mode_decision(requested, decision.mode, decision.reason);
        Ok(self.status(world))
    }

    /// Explicitly stage a mode switch for the next frame even when called outside a frame.
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::LockstepRefused`] on a lockstep world, or
    /// [`GpuPhysicsError::ComputeUnavailable`] when forcing `gpu` without a compute device.
    pub fn request_mode_next_frame(
        &mut self,
        world: &World,
        requested: RequestedMode,
    ) -> Result<GpuPhysicsStatus, GpuPhysicsError> {
        self.check_lockstep(world)?;
        let candidate_cfg = GpuPhysicsConfig {
            mode: requested,
            ..self.config
        };
        let decision = self.evaluate_for_config(&candidate_cfg)?;
        self.pending_mode = Some((requested, decision.mode, decision.reason));
        Ok(self.status(world))
    }

    /// Begin a tier-1 simulation frame, applying any needed awake-set isolation or GPU↔CPU pose
    /// handoff so tagged bodies are owned exclusively by one path for the frame.
    ///
    /// # Errors
    ///
    /// Returns `LockstepRefused`, `ComputeUnavailable`, or `BodyCap`.
    pub fn begin_frame(&mut self, world: &mut World) -> Result<GpuPhysicsMode, GpuPhysicsError> {
        self.check_lockstep(world)?;
        self.frame_in_progress = true;
        self.sync_ownership_for_active_mode(world)?;
        Ok(self.effective_mode)
    }

    /// Step the currently active path (GPU or CPU fallback) for the frame opened by
    /// [`Self::begin_frame`].
    ///
    /// # Errors
    ///
    /// Returns `LockstepRefused`, `ComputeUnavailable`, `BadParams`, or `BodyCap`.
    pub fn step_active_frame(
        &mut self,
        world: &mut World,
        dt: f32,
    ) -> Result<FrameStepOutcome, GpuPhysicsError> {
        self.check_lockstep(world)?;
        if !dt.is_finite() || dt <= 0.0 {
            return Err(GpuPhysicsError::BadParams);
        }
        let _span = tracing::trace_span!(
            "phys_gpu.step_frame",
            mode = self.effective_mode.as_str(),
            bodies = self.host.len()
        )
        .entered();
        match self.effective_mode {
            GpuPhysicsMode::Gpu => {
                #[cfg(feature = "experimental_gpu_physics")]
                {
                    let substeps = self.picker.substeps.max(1);
                    // Ensure tagged bodies remain outside the CPU awake set before stepping GPU.
                    let _ = disable_tagged_in_world(&self.host, world);
                    self.gpu_owns_bodies = true;
                    let _times = self.step_integrate_and_sleep(world, dt, substeps)?;
                    self.stats.frame_index += 1;
                    self.stats.gpu_integrate_dispatches += u64::from(substeps);
                    self.stats.last_frame_gpu_dispatches = substeps;
                    self.stats.last_frame_cpu_steps = 0;
                    Ok(FrameStepOutcome {
                        mode: GpuPhysicsMode::Gpu,
                        gpu_integrate_dispatches: substeps,
                        cpu_stepped_bodies: 0,
                        double_stepped_bodies: 0,
                    })
                }
                #[cfg(not(feature = "experimental_gpu_physics"))]
                {
                    Err(GpuPhysicsError::ComputeUnavailable)
                }
            }
            GpuPhysicsMode::Cpu => {
                let stepped = step_cpu_fallback(&mut self.host, world, dt)?;
                self.gpu_owns_bodies = false;
                self.stats.frame_index += 1;
                self.stats.cpu_steps += 1;
                self.stats.last_frame_cpu_steps = 1;
                self.stats.last_frame_gpu_dispatches = 0;
                self.stats.cpu_stepped_bodies += u64::from(stepped);
                Ok(FrameStepOutcome {
                    mode: GpuPhysicsMode::Cpu,
                    gpu_integrate_dispatches: 0,
                    cpu_stepped_bodies: stepped,
                    double_stepped_bodies: 0,
                })
            }
            GpuPhysicsMode::Off => Err(GpuPhysicsError::LockstepRefused),
        }
    }

    /// End the active frame and commit any queued mode switch for the next frame (performing the
    /// GPU→CPU or CPU→GPU pose handoff so the next frame starts cleanly on the new path).
    ///
    /// # Errors
    ///
    /// Returns `LockstepRefused`, `ComputeUnavailable`, or `BodyCap`.
    pub fn end_frame(&mut self, world: &mut World) -> Result<GpuPhysicsMode, GpuPhysicsError> {
        self.check_lockstep(world)?;
        self.frame_in_progress = false;
        if let Some((req, next_mode, next_reason)) = self.pending_mode.take() {
            let changed = next_mode != self.effective_mode;
            self.requested_mode = req;
            self.config.mode = req;
            self.effective_mode = next_mode;
            self.reason = next_reason;
            if changed {
                self.sync_ownership_for_active_mode(world)?;
            }
        }
        Ok(self.effective_mode)
    }

    /// Run a complete tier-1 frame (`begin_frame` → `step_active_frame` → `end_frame`) using the
    /// same public API in both GPU and CPU fallback modes. The GPU path integrates and sleeps;
    /// `step_gpu_frame` is the frame with broadphase, narrowphase and contact solve.
    ///
    /// # Errors
    ///
    /// Returns `LockstepRefused`, `ComputeUnavailable`, `BadParams`, or `BodyCap`.
    pub fn step_frame(&mut self, world: &mut World, dt: f32) -> Result<FrameStepOutcome, GpuPhysicsError> {
        let _ = self.begin_frame(world)?;
        let step_result = self.step_active_frame(world, dt);
        let end_result = self.end_frame(world);
        let outcome = step_result?;
        let _ = end_result?;
        Ok(outcome)
    }

    /// Tag a core body `(id, generation)` into the dense SoA layout.
    ///
    /// # Errors
    ///
    /// Returns `LockstepRefused`, `UnknownBody`, `ShapeUnsupported`, `BadParams`, or `BodyCap`.
    pub fn tag_body(&mut self, world: &World, id: BodyId, generation: u32) -> Result<u32, GpuPhysicsError> {
        self.check_lockstep(world)?;
        let max_bodies = self.effective_body_cap();
        let max_convex = self.effective_convex_vertex_cap();
        let slot = self
            .host
            .tag_body(world, id, generation, max_bodies, max_convex)?;
        #[cfg(feature = "experimental_gpu_physics")]
        {
            self.gpu_dirty = true;
        }
        Ok(slot)
    }

    /// Remove a tagged body from the GPU tier, leaving `u32::MAX` in the side table.
    ///
    /// # Errors
    ///
    /// Returns `LockstepRefused` or `UnknownBody`.
    pub fn untag_body(&mut self, world: &World, id: BodyId, generation: u32) -> Result<(), GpuPhysicsError> {
        self.check_lockstep(world)?;
        self.host.untag_body(id, generation)?;
        #[cfg(feature = "experimental_gpu_physics")]
        {
            self.gpu_dirty = true;
        }
        Ok(())
    }

    /// Synchronize tagged bodies from `world` into host (and GPU) buffers, dropping stale generations.
    ///
    /// # Errors
    ///
    /// Returns `LockstepRefused` or `BodyCap`.
    pub fn sync_from_world(&mut self, world: &World) -> Result<SyncReport, GpuPhysicsError> {
        self.check_lockstep(world)?;
        let report = self.host.sync_from_world(world);
        #[cfg(feature = "experimental_gpu_physics")]
        if self.effective_mode == GpuPhysicsMode::Gpu
            && self.device.is_some()
            && (self.gpu_buffers.is_none() || self.gpu_dirty || report.updated > 0)
        {
            self.ensure_gpu_uploaded()?;
        }
        Ok(report)
    }

    /// Upload wake flags (`WAKE_FLAG_AWAKE_NEIGHBOR`, `WAKE_FLAG_KINEMATIC_MOVED`) for `slot`.
    ///
    /// # Errors
    ///
    /// Returns `LockstepRefused` or `UnknownBody`.
    pub fn upload_wake_flags(
        &mut self,
        world: &World,
        slot: u32,
        wake_flags: u32,
    ) -> Result<(), GpuPhysicsError> {
        self.check_lockstep(world)?;
        self.host.set_wake_flags(slot, wake_flags)?;
        if wake_flags == 0 {
            return Ok(());
        }
        #[cfg(feature = "experimental_gpu_physics")]
        {
            if let (Some(dev), Some(gpu)) = (self.device.as_ref(), self.gpu_buffers.as_ref()) {
                let idx = slot as usize;
                if let (Some(flags), Some(sleep)) = (self.host.flags.get(idx), self.host.sleep.get(idx)) {
                    dev.upload_slot_wake_flags(gpu, slot, flags.sleep_state, sleep.wake_flags);
                }
            }
        }
        Ok(())
    }

    /// Overwrites a single slot's linear velocity on the GPU buffer only (leaving the CPU core
    /// body untouched). Used by non-authoritative GPU impulses and double-step isolation tests.
    ///
    /// # Errors
    ///
    /// Returns `LockstepRefused`, `ComputeUnavailable`, `UnknownBody`, or `BodyCap`.
    #[cfg(feature = "experimental_gpu_physics")]
    pub fn apply_gpu_only_velocity(
        &mut self,
        world: &World,
        slot: u32,
        velocity: [f32; 3],
    ) -> Result<(), GpuPhysicsError> {
        self.check_lockstep(world)?;
        if self.effective_mode != GpuPhysicsMode::Gpu || self.device.is_none() {
            return Err(GpuPhysicsError::ComputeUnavailable);
        }
        if (slot as usize) >= self.host.len() {
            return Err(GpuPhysicsError::UnknownBody);
        }
        if self.gpu_dirty || self.gpu_buffers.is_none() {
            self.ensure_gpu_uploaded()?;
        }
        let (Some(dev), Some(gpu)) = (self.device.as_ref(), self.gpu_buffers.as_ref()) else {
            return Err(GpuPhysicsError::ComputeUnavailable);
        };
        dev.write_slot_linear_velocity(gpu, slot, velocity);
        Ok(())
    }

    /// Returns a zero-readback [`PoseInstancedSource`] binding GPU `position` and `orientation`
    /// storage buffers directly for `regia_render` instanced drawing.
    ///
    /// In GPU mode, zero CPU↔GPU pose copies occur. In CPU mode, CPU-computed poses upload
    /// CPU→GPU with zero GPU→CPU readbacks.
    ///
    /// # Errors
    ///
    /// Returns `LockstepRefused`, `ComputeUnavailable`, or `BodyCap`.
    #[cfg(feature = "experimental_gpu_physics")]
    pub fn pose_instanced_source(
        &mut self,
        world: &World,
        config: PoseDrawConfig,
    ) -> Result<Option<PoseInstancedSource>, GpuPhysicsError> {
        self.check_lockstep(world)?;
        let occupied = self.occupied_slot_count();
        if occupied == 0 {
            return Ok(None);
        }
        if self.device.is_none() {
            return Err(GpuPhysicsError::ComputeUnavailable);
        }
        match self.effective_mode {
            GpuPhysicsMode::Gpu => {
                if self.gpu_dirty || self.gpu_buffers.is_none() {
                    self.ensure_gpu_uploaded()?;
                }
            }
            GpuPhysicsMode::Cpu => {
                self.upload_cpu_poses_for_draw()?;
            }
            GpuPhysicsMode::Off => return Err(GpuPhysicsError::LockstepRefused),
        }
        let Some(gpu) = self.gpu_buffers.as_ref() else {
            return Err(GpuPhysicsError::ComputeUnavailable);
        };
        Ok(pose_source_from_gpu_buffers(gpu, occupied, config))
    }

    /// Binds this tier's pose storage buffers directly into `handle` with zero GPU→CPU readbacks,
    /// returning the number of occupied debris instances bound for drawing.
    ///
    /// # Errors
    ///
    /// Returns `LockstepRefused`, `ComputeUnavailable`, or `BodyCap`.
    #[cfg(feature = "experimental_gpu_physics")]
    pub fn bind_pose_instanced(
        &mut self,
        world: &World,
        handle: &PoseInstancedHandle,
        config: PoseDrawConfig,
    ) -> Result<u32, GpuPhysicsError> {
        self.check_lockstep(world)?;
        let occupied = self.occupied_slot_count();
        if occupied == 0 {
            handle.clear_source();
            return Ok(0);
        }
        if self.device.is_none() {
            return Err(GpuPhysicsError::ComputeUnavailable);
        }
        match self.effective_mode {
            GpuPhysicsMode::Gpu => {
                if self.gpu_dirty || self.gpu_buffers.is_none() {
                    self.ensure_gpu_uploaded()?;
                }
            }
            GpuPhysicsMode::Cpu => {
                self.upload_cpu_poses_for_draw()?;
            }
            GpuPhysicsMode::Off => return Err(GpuPhysicsError::LockstepRefused),
        }
        let Some(gpu) = self.gpu_buffers.as_ref() else {
            return Err(GpuPhysicsError::ComputeUnavailable);
        };
        Ok(bind_gpu_poses_to_handle(gpu, occupied, handle, config))
    }

    /// Run one integrate substep on the GPU without running the sleep pass.
    ///
    /// # Errors
    ///
    /// Returns `LockstepRefused`, `ComputeUnavailable`, `BadParams`, or `BodyCap`.
    #[cfg(feature = "experimental_gpu_physics")]
    pub fn step_integrate_only(&mut self, world: &World, dt: f32) -> Result<(), GpuPhysicsError> {
        self.check_lockstep(world)?;
        if !dt.is_finite() || dt <= 0.0 {
            return Err(GpuPhysicsError::BadParams);
        }
        if self.effective_mode != GpuPhysicsMode::Gpu || self.device.is_none() {
            return Err(GpuPhysicsError::ComputeUnavailable);
        }
        if self.gpu_dirty || self.gpu_buffers.is_none() {
            self.ensure_gpu_uploaded()?;
        }
        let active_count = u32::try_from(self.host.len()).map_err(|_| GpuPhysicsError::BodyCap)?;
        let params = IntegrateStepParams {
            h: dt,
            inv_dt: 1.0 / dt,
            gravity: world.def().gravity.to_array(),
            max_linear_speed: world.def().max_linear_speed,
        };
        let (Some(dev), Some(gpu)) = (self.device.as_ref(), self.gpu_buffers.as_ref()) else {
            return Err(GpuPhysicsError::ComputeUnavailable);
        };
        dev.dispatch_integrate(gpu, active_count, &params)
    }

    /// Run `substeps` integrate dispatches followed by one sleep dispatch on the GPU.
    ///
    /// # Errors
    ///
    /// Returns `LockstepRefused`, `ComputeUnavailable`, `BadParams`, or `BodyCap`.
    #[cfg(feature = "experimental_gpu_physics")]
    pub fn step_integrate_and_sleep(
        &mut self,
        world: &World,
        dt: f32,
        substeps: u32,
    ) -> Result<CoreStepTimes, GpuPhysicsError> {
        self.check_lockstep(world)?;
        if !dt.is_finite() || dt <= 0.0 || substeps == 0 {
            return Err(GpuPhysicsError::BadParams);
        }
        if self.effective_mode != GpuPhysicsMode::Gpu || self.device.is_none() {
            return Err(GpuPhysicsError::ComputeUnavailable);
        }
        if self.gpu_dirty || self.gpu_buffers.is_none() {
            self.ensure_gpu_uploaded()?;
        }
        let active_count = u32::try_from(self.host.len()).map_err(|_| GpuPhysicsError::BodyCap)?;
        let params = IntegrateStepParams {
            h: dt / (substeps as f32),
            inv_dt: 1.0 / dt,
            gravity: world.def().gravity.to_array(),
            max_linear_speed: world.def().max_linear_speed,
        };
        let (Some(dev), Some(gpu)) = (self.device.as_ref(), self.gpu_buffers.as_ref()) else {
            return Err(GpuPhysicsError::ComputeUnavailable);
        };
        let times = dev.dispatch_frame_timed(
            gpu,
            active_count,
            &params,
            substeps,
            TIME_TO_SLEEP,
            world.def().enable_sleep,
        )?;
        // Clear pending host wake flags once the sleep pass has consumed them on the GPU.
        for (flags, sleep) in self.host.flags.iter_mut().zip(self.host.sleep.iter_mut()) {
            flags.sleep_state &= !6u32;
            sleep.wake_flags = 0;
        }
        Ok(times)
    }

    /// Read back the current GPU SoA buffers for test verification.
    ///
    /// # Errors
    ///
    /// Returns `LockstepRefused` or `ComputeUnavailable`.
    #[cfg(feature = "experimental_gpu_physics")]
    pub fn readback_soa(&self, world: &World) -> Result<SoaReadback, GpuPhysicsError> {
        self.check_lockstep(world)?;
        let (Some(dev), Some(gpu)) = (self.device.as_ref(), self.gpu_buffers.as_ref()) else {
            return Err(GpuPhysicsError::ComputeUnavailable);
        };
        let active_count = u32::try_from(self.host.len()).map_err(|_| GpuPhysicsError::BodyCap)?;
        let convex_count =
            u32::try_from(self.host.convex_vertex_count()).map_err(|_| GpuPhysicsError::BodyCap)?;
        dev.readback_soa(gpu, active_count, convex_count)
    }

    /// CPU-side extracted static BVH last uploaded to the GPU.
    #[must_use]
    pub const fn static_bvh_host(&self) -> &StaticBvhHostData {
        &self.static_bvh_host
    }

    /// Mark the static world dirty so the next `sync_static_world_if_dirty` call uploads it.
    pub fn mark_static_dirty(&mut self) {
        self.static_dirty = true;
    }

    /// Cumulative static BVH GPU upload count (increments only when uploaded on edit).
    #[must_use]
    pub fn static_upload_count(&self) -> u64 {
        #[cfg(feature = "experimental_gpu_physics")]
        {
            self.static_bvh_gpu
                .as_ref()
                .map_or(0, GpuStaticBvhBuffers::upload_count)
        }
        #[cfg(not(feature = "experimental_gpu_physics"))]
        {
            0
        }
    }

    /// Cumulative static BVH bytes copied to the GPU.
    #[must_use]
    pub fn static_bytes_copied(&self) -> u64 {
        #[cfg(feature = "experimental_gpu_physics")]
        {
            self.static_bvh_gpu
                .as_ref()
                .map_or(0, GpuStaticBvhBuffers::bytes_copied)
        }
        #[cfg(not(feature = "experimental_gpu_physics"))]
        {
            0
        }
    }

    /// GPU broadphase buffers if allocated (for downstream narrowphase and batched query lanes).
    #[cfg(feature = "experimental_gpu_physics")]
    #[must_use]
    pub fn broadphase_buffers(&self) -> Option<&GpuBroadphaseBuffers> {
        self.broadphase_buffers.as_ref()
    }

    /// GPU static BVH buffers if allocated (for downstream narrowphase and batched query lanes).
    #[cfg(feature = "experimental_gpu_physics")]
    #[must_use]
    pub fn static_bvh_gpu(&self) -> Option<&GpuStaticBvhBuffers> {
        self.static_bvh_gpu.as_ref()
    }

    /// Extract static geometry from `world` and upload it to the GPU static BVH buffers.
    ///
    /// # Errors
    ///
    /// Returns `LockstepRefused`, `ComputeUnavailable`, or `BodyCap`.
    #[cfg(feature = "experimental_gpu_physics")]
    pub fn upload_static_world(&mut self, world: &World) -> Result<StaticUploadReport, GpuPhysicsError> {
        self.check_lockstep(world)?;
        let data = StaticBvhHostData::extract_from_world(world);
        let prims = build_static_primitives(&data, Some(world));
        let report = self.upload_static_data_with_prims(world, data, prims)?;
        Ok(report)
    }

    /// Upload a prebuilt [`StaticBvhHostData`] directly to the GPU static BVH buffers.
    ///
    /// # Errors
    ///
    /// Returns `LockstepRefused`, `ComputeUnavailable`, or `BodyCap`.
    #[cfg(feature = "experimental_gpu_physics")]
    pub fn upload_static_data(
        &mut self,
        world: &World,
        data: StaticBvhHostData,
    ) -> Result<StaticUploadReport, GpuPhysicsError> {
        self.check_lockstep(world)?;
        let prims = build_static_primitives(&data, None);
        self.upload_static_data_with_prims(world, data, prims)
    }

    #[cfg(feature = "experimental_gpu_physics")]
    fn upload_static_data_with_prims(
        &mut self,
        world: &World,
        data: StaticBvhHostData,
        prims: Vec<GpuStaticPrim>,
    ) -> Result<StaticUploadReport, GpuPhysicsError> {
        self.check_lockstep(world)?;
        self.ensure_broadphase_ready()?;
        let (Some(dev), Some(pipe), Some(static_gpu)) = (
            self.device.as_ref(),
            self.broadphase_pipe.as_ref(),
            self.static_bvh_gpu.as_mut(),
        ) else {
            return Err(GpuPhysicsError::ComputeUnavailable);
        };
        let report = pipe.upload_static(dev, &data, static_gpu)?;
        self.static_bvh_host = data;
        self.static_prims_host = prims;
        self.static_dirty = false;
        self.static_prims_dirty = true;
        if let (Some(ns_pipe), Some(prim_gpu)) =
            (self.narrow_solve_pipe.as_ref(), self.static_prim_gpu.as_mut())
        {
            ns_pipe.upload_static_prims(dev, &self.static_prims_host, prim_gpu)?;
            self.static_prims_dirty = false;
        }
        Ok(report)
    }

    /// Upload the static BVH from `world` only if [`Self::mark_static_dirty`] was called since the
    /// last upload; otherwise performs zero GPU copies and returns `Ok(None)`.
    ///
    /// # Errors
    ///
    /// Returns `LockstepRefused`, `ComputeUnavailable`, or `BodyCap`.
    #[cfg(feature = "experimental_gpu_physics")]
    pub fn sync_static_world_if_dirty(
        &mut self,
        world: &World,
    ) -> Result<Option<StaticUploadReport>, GpuPhysicsError> {
        self.check_lockstep(world)?;
        if !self.static_dirty {
            return Ok(None);
        }
        let report = self.upload_static_world(world)?;
        self.static_dirty = false;
        Ok(Some(report))
    }

    /// Dispatch the five GPU broadphase passes without reading pairs back to the CPU.
    ///
    /// # Errors
    ///
    /// Returns `LockstepRefused`, `ComputeUnavailable`, or `BodyCap`.
    #[cfg(feature = "experimental_gpu_physics")]
    pub fn dispatch_broadphase(
        &mut self,
        world: &World,
        config: BroadphaseConfig,
    ) -> Result<BroadphaseStepOutput, GpuPhysicsError> {
        self.check_lockstep(world)?;
        if self.effective_mode != GpuPhysicsMode::Gpu || self.device.is_none() {
            return Err(GpuPhysicsError::ComputeUnavailable);
        }
        if self.gpu_dirty || self.gpu_buffers.is_none() {
            self.ensure_gpu_uploaded()?;
        }
        self.ensure_broadphase_ready()?;

        let active_bodies = u32::try_from(self.host.len()).map_err(|_| GpuPhysicsError::BodyCap)?;
        let max_pairs = config.effective_max_pairs(active_bodies);
        let max_static = config.effective_max_static_pairs(active_bodies);

        let (Some(dev), Some(bodies), Some(pipe), Some(static_gpu)) = (
            self.device.as_ref(),
            self.gpu_buffers.as_ref(),
            self.broadphase_pipe.as_ref(),
            self.static_bvh_gpu.as_ref(),
        ) else {
            return Err(GpuPhysicsError::ComputeUnavailable);
        };

        let needs_alloc = match self.broadphase_buffers.as_ref() {
            None => true,
            Some(bp) => {
                bp.body_capacity() < bodies.body_capacity()
                    || bp.max_pairs_capacity() < max_pairs
                    || (static_gpu.active_nodes() > 0 && bp.max_static_pairs_capacity() < max_static)
            }
        };
        if needs_alloc {
            self.broadphase_buffers =
                Some(pipe.allocate_buffers(dev, bodies, static_gpu, max_pairs, max_static)?);
        }

        let Some(bp) = self.broadphase_buffers.as_mut() else {
            return Err(GpuPhysicsError::ComputeUnavailable);
        };
        let bounds = config
            .scene_bounds_override
            .unwrap_or_else(|| center_bounds_from_positions(&self.host.position));
        pipe.dispatch_timed(
            dev,
            bodies,
            static_gpu,
            bp,
            BroadphaseDispatchParams {
                active_bodies,
                scene_bounds: bounds,
                config,
            },
        )
    }

    /// Dispatch the five GPU broadphase passes and read back flags, counts, and trusted pairs.
    ///
    /// # Errors
    ///
    /// Returns `LockstepRefused`, `ComputeUnavailable`, or `BodyCap`.
    #[cfg(feature = "experimental_gpu_physics")]
    pub fn step_broadphase_with_readback(
        &mut self,
        world: &World,
        config: BroadphaseConfig,
    ) -> Result<BroadphaseResult, GpuPhysicsError> {
        let out = self.dispatch_broadphase(world, config)?;
        let (Some(dev), Some(pipe), Some(bp)) = (
            self.device.as_ref(),
            self.broadphase_pipe.as_ref(),
            self.broadphase_buffers.as_ref(),
        ) else {
            return Err(GpuPhysicsError::ComputeUnavailable);
        };
        pipe.readback(dev, bp, out.active_bodies, out.stages)
    }

    /// Cumulative full frames stepped through `Self::step_gpu_frame`.
    #[must_use]
    pub const fn frame_counter(&self) -> u64 {
        self.frame_counter
    }

    /// CPU-side per-proxy static narrowphase primitives aligned with [`Self::static_bvh_host`].
    #[must_use]
    pub fn static_prims_host(&self) -> &[GpuStaticPrim] {
        &self.static_prims_host
    }

    /// GPU narrowphase, solver, and kinematic impulse buffers if allocated.
    #[cfg(feature = "experimental_gpu_physics")]
    #[must_use]
    pub fn narrow_solve_buffers(&self) -> Option<&GpuNarrowSolveBuffers> {
        self.narrow_solve_buffers.as_ref()
    }

    /// Run one complete tier-1 GPU physics frame (`substeps` × [integrate, broadphase,
    /// narrowphase, contact coloring, XPBD colored Gauss-Seidel / Jacobi overflow] followed by
    /// one sleep pass) with GPU timestamps and zero readback on the timed path.
    ///
    /// # Errors
    ///
    /// Returns `LockstepRefused`, `ComputeUnavailable`, `BadParams`, or `BodyCap`.
    #[cfg(feature = "experimental_gpu_physics")]
    pub fn step_gpu_frame(
        &mut self,
        world: &World,
        dt: f32,
        substeps: u32,
        bp_config: BroadphaseConfig,
        solver_config: SolverConfig,
    ) -> Result<FullFrameTimes, GpuPhysicsError> {
        self.check_lockstep(world)?;
        if !dt.is_finite() || dt <= 0.0 || substeps == 0 {
            return Err(GpuPhysicsError::BadParams);
        }
        solver_config.validate()?;
        if self.effective_mode != GpuPhysicsMode::Gpu || self.device.is_none() {
            return Err(GpuPhysicsError::ComputeUnavailable);
        }
        if self.gpu_dirty || self.gpu_buffers.is_none() {
            self.ensure_gpu_uploaded()?;
        }
        self.ensure_broadphase_ready()?;
        self.ensure_narrow_solve_ready()?;

        let active_bodies = u32::try_from(self.host.len()).map_err(|_| GpuPhysicsError::BodyCap)?;
        let max_pairs = bp_config.effective_max_pairs(active_bodies);
        let max_static = bp_config.effective_max_static_pairs(active_bodies);
        let max_manifolds = solver_config.effective_max_manifolds(max_pairs, max_static);
        let max_impulses = solver_config.effective_max_impulses(active_bodies);

        self.ensure_broadphase_buffers(max_pairs, max_static)?;
        self.ensure_narrow_solve_buffers(max_manifolds, max_impulses)?;

        let bounds = bp_config
            .scene_bounds_override
            .unwrap_or_else(|| center_bounds_from_positions(&self.host.position));
        let has_convex = self.host.convex_vertex_count() > 0;
        let frame = self.frame_counter;
        let int_params = IntegrateStepParams {
            h: dt / (substeps as f32),
            inv_dt: 1.0 / dt,
            gravity: world.def().gravity.to_array(),
            max_linear_speed: world.def().max_linear_speed,
        };

        let (
            Some(dev),
            Some(bp_pipe),
            Some(ns_pipe),
            Some(bodies),
            Some(bp),
            Some(static_bvh),
            Some(static_prims),
            Some(ns),
        ) = (
            self.device.as_ref(),
            self.broadphase_pipe.as_ref(),
            self.narrow_solve_pipe.as_ref(),
            self.gpu_buffers.as_ref(),
            self.broadphase_buffers.as_mut(),
            self.static_bvh_gpu.as_ref(),
            self.static_prim_gpu.as_ref(),
            self.narrow_solve_buffers.as_mut(),
        )
        else {
            return Err(GpuPhysicsError::ComputeUnavailable);
        };

        ns_pipe.upload_slot_body_keys(dev, &self.host, ns);
        let times = ns_pipe.dispatch_full_frame_timed(
            dev,
            FullFrameGpuTargets {
                bp_pipe,
                bodies,
                bp,
                static_bvh,
                static_prims,
                ns,
            },
            FullFrameDispatchParams {
                active_bodies,
                dt,
                substeps,
                integrate: int_params,
                time_to_sleep: TIME_TO_SLEEP,
                world_enable_sleep: world.def().enable_sleep,
                scene_bounds: bounds,
                has_convex,
                frame,
                broadphase: bp_config,
                solver: solver_config,
            },
        )?;
        self.frame_counter = self.frame_counter.saturating_add(1);
        for (flags, sleep) in self.host.flags.iter_mut().zip(self.host.sleep.iter_mut()) {
            flags.sleep_state &= !6u32;
            sleep.wake_flags = 0;
        }
        Ok(times)
    }

    /// Run one full tier-1 GPU physics frame and read back manifolds, coloring metadata, and
    /// kinematic impulse records for test verification.
    ///
    /// # Errors
    ///
    /// Returns `LockstepRefused`, `ComputeUnavailable`, `BadParams`, or `BodyCap`.
    #[cfg(feature = "experimental_gpu_physics")]
    pub fn step_frame_with_readback(
        &mut self,
        world: &World,
        dt: f32,
        substeps: u32,
        bp_config: BroadphaseConfig,
        solver_config: SolverConfig,
    ) -> Result<(FullFrameTimes, NarrowSolveReadback), GpuPhysicsError> {
        let times = self.step_gpu_frame(world, dt, substeps, bp_config, solver_config)?;
        let rb = self.readback_narrow_solve(world, solver_config.max_gs_colors)?;
        Ok((times, rb))
    }

    /// Run narrowphase, coloring, and XPBD solve on the most recent broadphase buffers without
    /// re-running integrate or broadphase.
    ///
    /// # Errors
    ///
    /// Returns `LockstepRefused`, `ComputeUnavailable`, `BadParams`, or `BodyCap`.
    #[cfg(feature = "experimental_gpu_physics")]
    pub fn step_narrow_solve_after_broadphase(
        &mut self,
        world: &World,
        h: f32,
        post_integrate: bool,
        clear_forces: bool,
        solver_config: SolverConfig,
    ) -> Result<NarrowSolveStageTimes, GpuPhysicsError> {
        self.check_lockstep(world)?;
        if !h.is_finite() || h <= 0.0 {
            return Err(GpuPhysicsError::BadParams);
        }
        solver_config.validate()?;
        if self.effective_mode != GpuPhysicsMode::Gpu || self.device.is_none() {
            return Err(GpuPhysicsError::ComputeUnavailable);
        }
        self.ensure_narrow_solve_ready()?;
        let active_bodies = u32::try_from(self.host.len()).map_err(|_| GpuPhysicsError::BodyCap)?;
        let (max_pairs, max_static) = self.broadphase_buffers.as_ref().map_or((64, 64), |bp| {
            (bp.max_pairs_capacity(), bp.max_static_pairs_capacity())
        });
        let max_manifolds = solver_config.effective_max_manifolds(max_pairs, max_static);
        let max_impulses = solver_config.effective_max_impulses(active_bodies);
        self.ensure_narrow_solve_buffers(max_manifolds, max_impulses)?;

        let has_convex = self.host.convex_vertex_count() > 0;
        let static_nodes = self
            .static_bvh_gpu
            .as_ref()
            .map_or(0, GpuStaticBvhBuffers::active_nodes);
        let frame = self.frame_counter;

        let (Some(dev), Some(ns_pipe), Some(bodies), Some(bp), Some(static_prims), Some(ns)) = (
            self.device.as_ref(),
            self.narrow_solve_pipe.as_ref(),
            self.gpu_buffers.as_ref(),
            self.broadphase_buffers.as_ref(),
            self.static_prim_gpu.as_ref(),
            self.narrow_solve_buffers.as_mut(),
        ) else {
            return Err(GpuPhysicsError::ComputeUnavailable);
        };
        ns_pipe.upload_slot_body_keys(dev, &self.host, ns);
        ns_pipe.dispatch_narrow_solve_after_broadphase(
            dev,
            bodies,
            bp,
            static_prims,
            ns,
            NarrowSolveDispatchParams {
                active_bodies,
                h,
                post_integrate,
                clear_forces,
                has_convex,
                static_nodes,
                frame,
                config: solver_config,
            },
        )
    }

    /// Read back narrowphase manifolds, coloring metadata, kinematic impulses, and cleared forces.
    ///
    /// # Errors
    ///
    /// Returns `LockstepRefused`, `ComputeUnavailable`, or `BodyCap`.
    #[cfg(feature = "experimental_gpu_physics")]
    pub fn readback_narrow_solve(
        &self,
        world: &World,
        max_gs_colors: u32,
    ) -> Result<NarrowSolveReadback, GpuPhysicsError> {
        self.check_lockstep(world)?;
        let (Some(dev), Some(ns_pipe), Some(bodies), Some(ns)) = (
            self.device.as_ref(),
            self.narrow_solve_pipe.as_ref(),
            self.gpu_buffers.as_ref(),
            self.narrow_solve_buffers.as_ref(),
        ) else {
            return Err(GpuPhysicsError::ComputeUnavailable);
        };
        let active_bodies = u32::try_from(self.host.len()).map_err(|_| GpuPhysicsError::BodyCap)?;
        ns_pipe.readback(dev, bodies, ns, active_bodies, max_gs_colors)
    }

    #[cfg(feature = "experimental_gpu_physics")]
    fn ensure_broadphase_buffers(&mut self, max_pairs: u32, max_static: u32) -> Result<(), GpuPhysicsError> {
        let (Some(dev), Some(bodies), Some(pipe), Some(static_gpu)) = (
            self.device.as_ref(),
            self.gpu_buffers.as_ref(),
            self.broadphase_pipe.as_ref(),
            self.static_bvh_gpu.as_ref(),
        ) else {
            return Err(GpuPhysicsError::ComputeUnavailable);
        };
        let needs_alloc = match self.broadphase_buffers.as_ref() {
            None => true,
            Some(bp) => {
                bp.body_capacity() < bodies.body_capacity()
                    || bp.max_pairs_capacity() < max_pairs
                    || (static_gpu.active_nodes() > 0 && bp.max_static_pairs_capacity() < max_static)
            }
        };
        if needs_alloc {
            self.broadphase_buffers =
                Some(pipe.allocate_buffers(dev, bodies, static_gpu, max_pairs, max_static)?);
        }
        Ok(())
    }

    #[cfg(feature = "experimental_gpu_physics")]
    fn ensure_narrow_solve_ready(&mut self) -> Result<(), GpuPhysicsError> {
        let Some(dev) = self.device.as_ref() else {
            return Err(GpuPhysicsError::ComputeUnavailable);
        };
        if self.narrow_solve_pipe.is_none() {
            self.narrow_solve_pipe = Some(GpuNarrowSolvePipeline::new(dev)?);
        }
        if self.static_prim_gpu.is_none() {
            let Some(pipe) = self.narrow_solve_pipe.as_ref() else {
                return Err(GpuPhysicsError::ComputeUnavailable);
            };
            self.static_prim_gpu = Some(pipe.allocate_empty_static_prims(dev)?);
            if !self.static_prims_host.is_empty() {
                self.static_prims_dirty = true;
            }
        }
        if self.static_prims_dirty {
            let (Some(pipe), Some(prim_gpu)) =
                (self.narrow_solve_pipe.as_ref(), self.static_prim_gpu.as_mut())
            else {
                return Err(GpuPhysicsError::ComputeUnavailable);
            };
            pipe.upload_static_prims(dev, &self.static_prims_host, prim_gpu)?;
            self.static_prims_dirty = false;
        }
        Ok(())
    }

    #[cfg(feature = "experimental_gpu_physics")]
    fn ensure_narrow_solve_buffers(
        &mut self,
        max_manifolds: u32,
        max_impulses: u32,
    ) -> Result<(), GpuPhysicsError> {
        let (Some(dev), Some(pipe), Some(bodies), Some(bp), Some(static_prims)) = (
            self.device.as_ref(),
            self.narrow_solve_pipe.as_ref(),
            self.gpu_buffers.as_ref(),
            self.broadphase_buffers.as_ref(),
            self.static_prim_gpu.as_ref(),
        ) else {
            return Err(GpuPhysicsError::ComputeUnavailable);
        };
        let needs_alloc = match self.narrow_solve_buffers.as_ref() {
            None => true,
            Some(ns) => {
                ns.body_capacity() < bodies.body_capacity()
                    || ns.max_manifolds_capacity() < max_manifolds
                    || ns.max_impulses_capacity() < max_impulses
            }
        };
        if needs_alloc {
            self.narrow_solve_buffers =
                Some(pipe.allocate_buffers(dev, bodies, bp, static_prims, max_manifolds, max_impulses)?);
        }
        Ok(())
    }

    #[cfg(feature = "experimental_gpu_physics")]
    fn ensure_broadphase_ready(&mut self) -> Result<(), GpuPhysicsError> {
        let Some(dev) = self.device.as_ref() else {
            return Err(GpuPhysicsError::ComputeUnavailable);
        };
        if self.broadphase_pipe.is_none() {
            self.broadphase_pipe = Some(GpuBroadphasePipeline::new(dev)?);
        }
        if self.static_bvh_gpu.is_none() {
            let Some(pipe) = self.broadphase_pipe.as_ref() else {
                return Err(GpuPhysicsError::ComputeUnavailable);
            };
            self.static_bvh_gpu = Some(pipe.allocate_empty_static(dev)?);
        }
        Ok(())
    }

    fn evaluate_for_config(&self, config: &GpuPhysicsConfig) -> Result<PickerDecision, GpuPhysicsError> {
        if config.mode == RequestedMode::Gpu && !self.has_compute_device() {
            return Err(GpuPhysicsError::ComputeUnavailable);
        }
        let mut decision = evaluate_picker(self.authority, self.probe.as_ref(), &self.picker_table, config)?;
        if !self.has_compute_device() && decision.mode == GpuPhysicsMode::Gpu {
            decision.mode = GpuPhysicsMode::Cpu;
            decision.reason = crate::guard::REASON_COMPUTE_UNAVAILABLE;
        }
        Ok(decision)
    }

    fn clamped_pipeline_variant(&self, candidate: ShaderPipelineVariant) -> ShaderPipelineVariant {
        #[cfg(feature = "experimental_gpu_physics")]
        {
            if let Some(dev) = self.device.as_ref() {
                return match (candidate, dev.bound_pipeline_variant()) {
                    (ShaderPipelineVariant::Subgroup, ShaderPipelineVariant::Subgroup) => {
                        ShaderPipelineVariant::Subgroup
                    }
                    _ => ShaderPipelineVariant::Baseline,
                };
            }
        }
        let _ = candidate;
        ShaderPipelineVariant::Baseline
    }

    fn apply_mode_decision(
        &mut self,
        req: RequestedMode,
        next_mode: GpuPhysicsMode,
        next_reason: &'static str,
    ) {
        if self.frame_in_progress {
            self.pending_mode = Some((req, next_mode, next_reason));
        } else {
            self.requested_mode = req;
            self.effective_mode = next_mode;
            self.reason = next_reason;
            self.pending_mode = None;
        }
    }

    fn sync_ownership_for_active_mode(&mut self, world: &mut World) -> Result<(), GpuPhysicsError> {
        match self.effective_mode {
            GpuPhysicsMode::Gpu => {
                if !self.gpu_owns_bodies {
                    // CPU -> GPU handoff: copy live poses/velocities from enabled core bodies and
                    // reset GPU sleep timers before removing them from the CPU awake set.
                    let _ = self.host.sync_from_world(world);
                    for (flags, sleep) in self.host.flags.iter_mut().zip(self.host.sleep.iter_mut()) {
                        flags.sleep_state = SLEEP_STATE_AWAKE;
                        sleep.time = 0.0;
                        sleep.wake_flags = 0;
                    }
                    #[cfg(feature = "experimental_gpu_physics")]
                    {
                        self.gpu_dirty = true;
                        self.ensure_gpu_uploaded()?;
                    }
                    let _ = disable_tagged_in_world(&self.host, world);
                    self.gpu_owns_bodies = true;
                    if self.stats.frame_index > 0 {
                        self.stats.mode_switches += 1;
                    }
                } else {
                    #[cfg(feature = "experimental_gpu_physics")]
                    if self.gpu_dirty || self.gpu_buffers.is_none() {
                        self.ensure_gpu_uploaded()?;
                    }
                    let _ = disable_tagged_in_world(&self.host, world);
                }
                Ok(())
            }
            GpuPhysicsMode::Cpu => {
                if self.gpu_owns_bodies {
                    // GPU -> CPU handoff: copy latest GPU poses/velocities back into core bodies
                    // and return them to the CPU awake set (exact body IDs, shapes, and masses).
                    #[cfg(feature = "experimental_gpu_physics")]
                    if let (Some(dev), Some(gpu)) = (self.device.as_ref(), self.gpu_buffers.as_ref()) {
                        let active_count =
                            u32::try_from(self.host.len()).map_err(|_| GpuPhysicsError::BodyCap)?;
                        if active_count > 0 {
                            let rb = dev.readback_poses_and_velocities(gpu, active_count)?;
                            let _ = crate::fallback::apply_gpu_poses_to_world(
                                &mut self.host,
                                world,
                                &rb.position,
                                &rb.orientation,
                                &rb.linear_velocity,
                                &rb.angular_velocity,
                            );
                        }
                    }
                    let _ = enable_tagged_in_world(&self.host, world);
                    self.gpu_owns_bodies = false;
                    self.stats.mode_switches += 1;
                } else {
                    let _ = enable_tagged_in_world(&self.host, world);
                }
                Ok(())
            }
            GpuPhysicsMode::Off => Err(GpuPhysicsError::LockstepRefused),
        }
    }

    #[cfg(feature = "experimental_gpu_physics")]
    fn ensure_gpu_uploaded(&mut self) -> Result<(), GpuPhysicsError> {
        let Some(dev) = self.device.as_ref() else {
            return Err(GpuPhysicsError::ComputeUnavailable);
        };
        let body_count = u32::try_from(self.host.len()).map_err(|_| GpuPhysicsError::BodyCap)?;
        let convex_count =
            u32::try_from(self.host.convex_vertex_count()).map_err(|_| GpuPhysicsError::BodyCap)?;
        if self.gpu_buffers.is_none() {
            self.gpu_buffers = Some(dev.allocate_buffers(body_count, convex_count)?);
        }
        let Some(gpu) = self.gpu_buffers.as_mut() else {
            return Err(GpuPhysicsError::ComputeUnavailable);
        };
        dev.upload_all(&self.host, gpu)?;
        self.gpu_dirty = false;
        Ok(())
    }

    #[cfg(feature = "experimental_gpu_physics")]
    fn upload_cpu_poses_for_draw(&mut self) -> Result<(), GpuPhysicsError> {
        let Some(dev) = self.device.as_ref() else {
            return Err(GpuPhysicsError::ComputeUnavailable);
        };
        let body_count = u32::try_from(self.host.len()).map_err(|_| GpuPhysicsError::BodyCap)?;
        let convex_count =
            u32::try_from(self.host.convex_vertex_count()).map_err(|_| GpuPhysicsError::BodyCap)?;
        if self.gpu_buffers.is_none() {
            self.gpu_buffers = Some(dev.allocate_buffers(body_count, convex_count)?);
        }
        let Some(gpu) = self.gpu_buffers.as_mut() else {
            return Err(GpuPhysicsError::ComputeUnavailable);
        };
        dev.upload_poses_only(&self.host, gpu)
    }

    fn has_compute_device(&self) -> bool {
        #[cfg(feature = "experimental_gpu_physics")]
        {
            self.device.is_some()
        }
        #[cfg(not(feature = "experimental_gpu_physics"))]
        {
            false
        }
    }

    fn is_lockstep_for(&self, world: &World) -> bool {
        self.authority.is_lockstep() || world.def().mode == Mode::Strict
    }

    fn check_lockstep(&self, world: &World) -> Result<(), GpuPhysicsError> {
        if self.is_lockstep_for(world) {
            Err(GpuPhysicsError::LockstepRefused)
        } else {
            Ok(())
        }
    }
}
