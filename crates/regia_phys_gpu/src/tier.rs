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
#[cfg(feature = "experimental_gpu_physics")]
use crate::coupling::gpu::GpuCouplingPipeline;
use crate::coupling::{
    ApplyImpulsesReport, CouplingStats, CpuImpulse, ImpulseBatch, ImpulseRing, ObstacleSyncReport,
    apply_gpu_impulses as apply_gpu_impulses_to_world,
};
#[cfg(feature = "experimental_gpu_physics")]
use crate::coupling::{CouplingTimingReport, GpuObstacleUpload};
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
use crate::layout::{ObstacleSlotOutcome, SLEEP_STATE_AWAKE, SlotOwnership, SoaHostBuffers, SyncReport};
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
use crate::queries::gpu::{GpuQueryPipeline, QueryGpuContext};
use crate::queries::oracle::{overlap_batch_oracle, ray_batch_oracle, shape_cast_batch_oracle};
use crate::queries::{
    OverlapQuery, PendingQueryData, QueryResults, QueryRouting, QueryToken, QueryTokenStore, RayQuery,
    ShapeCastQuery, cast_ray_on_cpu_core,
};
#[cfg(feature = "experimental_gpu_physics")]
use crate::queries::{QueryTimingReport, RayHit};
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
    query_epoch: u64,
    #[cfg(feature = "experimental_gpu_physics")]
    query_bvh_stale: bool,
    gpu_query_count: u64,
    impulse_ring: ImpulseRing,
    coupling_stats: CouplingStats,
    query_tokens: QueryTokenStore,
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
    #[cfg(feature = "experimental_gpu_physics")]
    coupling_pipe: Option<GpuCouplingPipeline>,
    #[cfg(feature = "experimental_gpu_physics")]
    query_pipe: Option<GpuQueryPipeline>,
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
            query_epoch: 0,
            #[cfg(feature = "experimental_gpu_physics")]
            query_bvh_stale: true,
            gpu_query_count: 0,
            impulse_ring: ImpulseRing::default(),
            coupling_stats: CouplingStats::default(),
            query_tokens: QueryTokenStore::default(),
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
            #[cfg(feature = "experimental_gpu_physics")]
            coupling_pipe: None,
            #[cfg(feature = "experimental_gpu_physics")]
            query_pipe: None,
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
            #[cfg(feature = "experimental_gpu_physics")]
            query_epoch: 0,
            #[cfg(feature = "experimental_gpu_physics")]
            query_bvh_stale: true,
            gpu_query_count: 0,
            impulse_ring: ImpulseRing::default(),
            coupling_stats: CouplingStats::default(),
            query_tokens: QueryTokenStore::default(),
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
            coupling_pipe: None,
            query_pipe: None,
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
        self.picker = decision.picker_config;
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
        let _span = tracing::info_span!(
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
                    self.frame_counter = self.frame_counter.saturating_add(1);
                    self.query_epoch = self.query_epoch.saturating_add(1);
                    self.query_bvh_stale = true;
                    let promoted = self.impulse_ring.promote_ready(self.frame_counter);
                    self.coupling_stats.total_impulses_received += promoted;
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
                self.frame_counter = self.frame_counter.saturating_add(1);
                #[cfg(feature = "experimental_gpu_physics")]
                {
                    self.query_epoch = self.query_epoch.saturating_add(1);
                    self.query_bvh_stale = true;
                }
                let promoted = self.impulse_ring.promote_ready(self.frame_counter);
                self.coupling_stats.total_impulses_received += promoted;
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
            // The body cap depends on the mode, so a queued switch brings its own cap.
            if let Ok(decision) = self.evaluate_for_config(&self.config) {
                self.picker = decision.picker_config;
            }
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
            self.query_epoch = self.query_epoch.saturating_add(1);
            self.query_bvh_stale = true;
            self.gpu_dirty = true;
            if let Some(qp) = self.query_pipe.as_mut() {
                qp.invalidate_packed();
            }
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
            self.query_epoch = self.query_epoch.saturating_add(1);
            self.query_bvh_stale = true;
            self.gpu_dirty = true;
            if let Some(qp) = self.query_pipe.as_mut() {
                qp.invalidate_packed();
            }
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
    /// Before the dispatch, accumulated force and torque are copied from `world` into the host
    /// dynamics words and uploaded when they differ. Poses are not copied. On success those loads
    /// are cleared on the host dynamics buffer, the GPU dynamics buffer, and each live GPU-owned
    /// tagged core body. Gravity scale and damping are kept. The shader binding is read-only and
    /// every substep of a frame shares one upload, so the clear happens after the dispatch returns
    /// rather than inside the shader.
    ///
    /// # Errors
    ///
    /// Returns `LockstepRefused`, `ComputeUnavailable`, `BadParams`, or `BodyCap`.
    #[cfg(feature = "experimental_gpu_physics")]
    pub fn step_integrate_only(&mut self, world: &mut World, dt: f32) -> Result<(), GpuPhysicsError> {
        self.check_lockstep(world)?;
        if !dt.is_finite() || dt <= 0.0 {
            return Err(GpuPhysicsError::BadParams);
        }
        if self.effective_mode != GpuPhysicsMode::Gpu || self.device.is_none() {
            return Err(GpuPhysicsError::ComputeUnavailable);
        }
        // The core body may have gained a load after the last full upload. Copy force and torque
        // only, then publish that buffer. A full upload would write the frozen core pose over
        // the GPU-integrated one.
        let loads_changed = self.host.pull_external_loads(world);
        self.publish_dynamics_for_integrate(loads_changed)?;
        let active_count = u32::try_from(self.host.len()).map_err(|_| GpuPhysicsError::BodyCap)?;
        let params = IntegrateStepParams {
            h: dt,
            inv_dt: 1.0 / dt,
            gravity: world.def().gravity.to_array(),
            max_linear_speed: world.def().max_linear_speed,
        };
        let step = {
            let (Some(dev), Some(gpu)) = (self.device.as_ref(), self.gpu_buffers.as_ref()) else {
                return Err(GpuPhysicsError::ComputeUnavailable);
            };
            dev.dispatch_integrate(gpu, active_count, &params)
        };
        step?;
        self.consume_applied_loads(world)
    }

    /// Run `substeps` integrate dispatches followed by one sleep dispatch on the GPU.
    ///
    /// On success, accumulated force and torque are cleared the same way as
    /// [`Self::step_integrate_only`]: once, after every substep has read the loads.
    ///
    /// # Errors
    ///
    /// Returns `LockstepRefused`, `ComputeUnavailable`, `BadParams`, or `BodyCap`.
    #[cfg(feature = "experimental_gpu_physics")]
    pub fn step_integrate_and_sleep(
        &mut self,
        world: &mut World,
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
        // The core body may have gained a load after the last full upload. Copy force and torque
        // only, then publish that buffer. A full upload would write the frozen core pose over
        // the GPU-integrated one.
        let loads_changed = self.host.pull_external_loads(world);
        self.publish_dynamics_for_integrate(loads_changed)?;
        let active_count = u32::try_from(self.host.len()).map_err(|_| GpuPhysicsError::BodyCap)?;
        let params = IntegrateStepParams {
            h: dt / (substeps as f32),
            inv_dt: 1.0 / dt,
            gravity: world.def().gravity.to_array(),
            max_linear_speed: world.def().max_linear_speed,
        };
        let times = {
            let (Some(dev), Some(gpu)) = (self.device.as_ref(), self.gpu_buffers.as_ref()) else {
                return Err(GpuPhysicsError::ComputeUnavailable);
            };
            dev.dispatch_frame_timed(
                gpu,
                active_count,
                &params,
                substeps,
                TIME_TO_SLEEP,
                world.def().enable_sleep,
            )
        }?;
        // Clear pending host wake flags once the sleep pass has consumed them on the GPU.
        for (flags, sleep) in self.host.flags.iter_mut().zip(self.host.sleep.iter_mut()) {
            flags.sleep_state &= !6u32;
            sleep.wake_flags = 0;
        }
        self.consume_applied_loads(world)?;
        Ok(times)
    }

    /// Publish host dynamics before an integrate dispatch.
    ///
    /// A dirty body list or a missing buffer still takes the full upload. Otherwise only the
    /// dynamics buffer is written, and only when `SoaHostBuffers::pull_external_loads` changed
    /// a force or torque word.
    #[cfg(feature = "experimental_gpu_physics")]
    fn publish_dynamics_for_integrate(&mut self, loads_changed: bool) -> Result<(), GpuPhysicsError> {
        if self.gpu_dirty || self.gpu_buffers.is_none() {
            self.ensure_gpu_uploaded()?;
            return Ok(());
        }
        if !loads_changed {
            return Ok(());
        }
        let (Some(dev), Some(gpu)) = (self.device.as_ref(), self.gpu_buffers.as_ref()) else {
            return Err(GpuPhysicsError::ComputeUnavailable);
        };
        dev.upload_dynamics(&self.host, gpu);
        Ok(())
    }

    /// Zero force and torque xyz after the GPU frame has applied them.
    ///
    /// `gravity_scale` and both damping terms stay in the same words. The dynamics buffer is
    /// uploaded again only when a cleared component was non-zero, so a later frame does not
    /// repeat the kick and an already-zero frame does not copy the buffer. The core clear
    /// matches the tagged generation and skips CPU obstacle slots, so a recycled body slot or
    /// coupled obstacle keeps its loads. `gpu_dirty` is left false: the host words already match
    /// the upload.
    #[cfg(feature = "experimental_gpu_physics")]
    fn consume_applied_loads(&mut self, world: &mut World) -> Result<(), GpuPhysicsError> {
        let mut dirty = false;
        let slots = self.host.len();
        for slot in 0..slots {
            if self.host.is_cpu_obstacle(slot as u32) {
                continue;
            }
            if let Some(record) = self.host.dynamics.get_mut(slot) {
                let force = &mut record.force_gravity_scale;
                let torque = &mut record.torque_linear_damping;
                if force[0] != 0.0
                    || force[1] != 0.0
                    || force[2] != 0.0
                    || torque[0] != 0.0
                    || torque[1] != 0.0
                    || torque[2] != 0.0
                {
                    force[0] = 0.0;
                    force[1] = 0.0;
                    force[2] = 0.0;
                    torque[0] = 0.0;
                    torque[1] = 0.0;
                    torque[2] = 0.0;
                    dirty = true;
                }
            }
        }
        self.host.clear_matching_accumulated_loads(world);
        if dirty {
            let (Some(dev), Some(gpu)) = (self.device.as_ref(), self.gpu_buffers.as_ref()) else {
                return Err(GpuPhysicsError::ComputeUnavailable);
            };
            dev.upload_dynamics(&self.host, gpu);
        }
        Ok(())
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
        self.query_epoch = self.query_epoch.saturating_add(1);
        self.query_bvh_stale = true;
        if let Some(qp) = self.query_pipe.as_mut() {
            qp.invalidate_packed();
        }
        for (flags, sleep) in self.host.flags.iter_mut().zip(self.host.sleep.iter_mut()) {
            flags.sleep_state &= !6u32;
            sleep.wake_flags = 0;
        }
        // Only run kinematic impulse ring staging when at least one CPU obstacle is registered,
        // keeping the 100k debris-only frame completely free of readback/coupling overhead.
        if self.host.cpu_obstacle_count() > 0 {
            self.ensure_coupling_ready()?;
            self.drain_ready_gpu_impulses_internal()?;
            if let (Some(dev), Some(ns), Some(cp)) = (
                self.device.as_ref(),
                self.narrow_solve_buffers.as_ref(),
                self.coupling_pipe.as_mut(),
            ) {
                cp.enqueue_impulse_copy(dev, ns, frame)?;
            }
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

    // -----------------------------------------------------------------------
    // CPU kinematic obstacle coupling & one-frame-late impulse ring (spec § 5)
    // -----------------------------------------------------------------------

    /// Cumulative coupling counters (impulses received, applied, dropped stale, obstacle uploads).
    #[must_use]
    pub const fn coupling_stats(&self) -> CouplingStats {
        self.coupling_stats
    }

    /// Number of registered CPU-coupled kinematic obstacle slots.
    #[must_use]
    pub fn cpu_obstacle_count(&self) -> u32 {
        u32::try_from(self.host.cpu_obstacle_count()).unwrap_or(u32::MAX)
    }

    /// Number of impulse records currently ready in the one-frame-late impulse ring.
    #[must_use]
    pub fn ready_impulse_count(&self) -> usize {
        self.impulse_ring.ready_record_count()
    }

    /// Number of pending unread batched query tokens.
    #[must_use]
    pub fn pending_query_tokens(&self) -> usize {
        self.query_tokens.len()
    }

    /// Cumulative number of queries dispatched on the GPU tier (never incremented by hashed CPU
    /// rays or lockstep worlds).
    #[must_use]
    pub const fn gpu_query_count(&self) -> u64 {
        self.gpu_query_count
    }

    /// Register a CPU sim body `(id, generation)` as a kinematic obstacle in the GPU tier
    /// (`flags.body_type = BODY_TYPE_KINEMATIC`, `inv_mass = 0`, never integrated on GPU;
    /// spec 146 § 5).
    ///
    /// If the body is already simulated by the GPU tier, it is not uploaded a second time and its
    /// existing slot is returned.
    ///
    /// # Errors
    ///
    /// Returns `LockstepRefused`, `UnknownBody`, `ShapeUnsupported`, `BadParams`, or `BodyCap`.
    pub fn register_cpu_obstacle(
        &mut self,
        world: &World,
        id: BodyId,
        generation: u32,
    ) -> Result<u32, GpuPhysicsError> {
        self.check_lockstep(world)?;
        let max_bodies = self.effective_body_cap();
        let max_convex = self.effective_convex_vertex_cap();
        let outcome = self
            .host
            .register_cpu_obstacle(world, id, generation, max_bodies, max_convex)?;
        match outcome {
            ObstacleSlotOutcome::AlreadyGpuSimulated(slot) => Ok(slot),
            ObstacleSlotOutcome::Uploaded {
                slot,
                newly_allocated,
            } => {
                #[cfg(feature = "experimental_gpu_physics")]
                {
                    self.query_epoch = self.query_epoch.saturating_add(1);
                    self.query_bvh_stale = true;
                    if newly_allocated {
                        self.gpu_dirty = true;
                    }
                    if let Some(qp) = self.query_pipe.as_mut() {
                        qp.invalidate_packed();
                    }
                }
                let _ = newly_allocated;
                Ok(slot)
            }
        }
    }

    /// Unregister a previously registered CPU kinematic obstacle.
    ///
    /// # Errors
    ///
    /// Returns `LockstepRefused` or `UnknownBody`.
    pub fn unregister_cpu_obstacle(
        &mut self,
        world: &World,
        id: BodyId,
        generation: u32,
    ) -> Result<(), GpuPhysicsError> {
        self.check_lockstep(world)?;
        self.host.unregister_cpu_obstacle(id, generation)?;
        #[cfg(feature = "experimental_gpu_physics")]
        {
            self.query_epoch = self.query_epoch.saturating_add(1);
            self.query_bvh_stale = true;
            self.gpu_dirty = true;
            if let Some(qp) = self.query_pipe.as_mut() {
                qp.invalidate_packed();
            }
        }
        Ok(())
    }

    /// Register or refresh a slice of CPU bodies as kinematic obstacles from `world` and upload
    /// their poses, velocities, and AABBs to the GPU without double-uploading GPU-simulated bodies.
    ///
    /// # Errors
    ///
    /// Returns `LockstepRefused`, `ShapeUnsupported`, `BadParams`, `BodyCap`, or `ComputeUnavailable`.
    pub fn sync_cpu_obstacles(
        &mut self,
        world: &World,
        obstacles: &[(BodyId, u32)],
    ) -> Result<ObstacleSyncReport, GpuPhysicsError> {
        self.check_lockstep(world)?;
        let _span = tracing::info_span!("phys_gpu.sync_cpu_obstacles", count = obstacles.len()).entered();
        let max_bodies = self.effective_body_cap();
        let max_convex = self.effective_convex_vertex_cap();
        let mut report = ObstacleSyncReport::default();
        let mut any_new = false;
        #[cfg(feature = "experimental_gpu_physics")]
        let mut uploads = Vec::with_capacity(obstacles.len());

        for &(id, generation) in obstacles {
            match self
                .host
                .register_cpu_obstacle(world, id, generation, max_bodies, max_convex)
            {
                Ok(ObstacleSlotOutcome::AlreadyGpuSimulated(_)) => {
                    report.skipped_gpu_owned += 1;
                }
                Ok(ObstacleSlotOutcome::Uploaded {
                    slot,
                    newly_allocated,
                }) => {
                    report.uploaded += 1;
                    any_new |= newly_allocated;
                    #[cfg(feature = "experimental_gpu_physics")]
                    uploads.push(self.build_obstacle_upload(slot));
                    let _ = slot;
                }
                Err(GpuPhysicsError::UnknownBody) => {
                    report.dropped_stale += 1;
                }
                Err(err) => return Err(err),
            }
        }

        #[cfg(feature = "experimental_gpu_physics")]
        {
            self.query_epoch = self.query_epoch.saturating_add(1);
            self.query_bvh_stale = true;
            if any_new {
                self.gpu_dirty = true;
            }
            if let Some(qp) = self.query_pipe.as_mut() {
                qp.invalidate_packed();
            }
            if self.effective_mode == GpuPhysicsMode::Gpu && self.device.is_some() {
                if self.gpu_buffers.is_none() || self.gpu_dirty {
                    self.ensure_gpu_uploaded()?;
                } else if !uploads.is_empty() {
                    self.scatter_obstacle_uploads(&uploads)?;
                }
            }
        }
        let _ = any_new;
        self.coupling_stats.obstacle_uploads += 1;
        report.obstacle_count = self.cpu_obstacle_count();
        Ok(report)
    }

    /// Refresh and upload every currently registered CPU kinematic obstacle from `world` into the
    /// GPU SoA buffers without disturbing GPU-simulated dynamic slots.
    ///
    /// # Errors
    ///
    /// Returns `LockstepRefused`, `BodyCap`, or `ComputeUnavailable`.
    pub fn upload_cpu_obstacles(&mut self, world: &World) -> Result<ObstacleSyncReport, GpuPhysicsError> {
        self.check_lockstep(world)?;
        let _span = tracing::info_span!(
            "phys_gpu.upload_cpu_obstacles",
            obstacles = self.host.cpu_obstacle_count()
        )
        .entered();
        let mut report = ObstacleSyncReport::default();
        #[cfg(feature = "experimental_gpu_physics")]
        let mut uploads = Vec::with_capacity(self.host.cpu_obstacle_count());

        let count = self.host.side_table.len();
        for slot in 0..count {
            let slot_u32 = slot as u32;
            if self.host.slot_ownership(slot_u32) != Some(SlotOwnership::CpuObstacle) {
                continue;
            }
            let Some(key) = self.host.side_table.body_at_slot(slot_u32) else {
                continue;
            };
            let Some(pose) = world.body_obstacle_pose(key.id, key.generation) else {
                self.host.dropped_stale_records += 1;
                report.dropped_stale += 1;
                continue;
            };
            self.host.write_obstacle_pose_to_slot(slot, pose);
            #[cfg(feature = "experimental_gpu_physics")]
            uploads.push(self.build_obstacle_upload(slot_u32));
            report.uploaded += 1;
        }

        #[cfg(feature = "experimental_gpu_physics")]
        {
            self.query_epoch = self.query_epoch.saturating_add(1);
            self.query_bvh_stale = true;
            if let Some(qp) = self.query_pipe.as_mut() {
                qp.invalidate_packed();
            }
            if self.effective_mode == GpuPhysicsMode::Gpu && self.device.is_some() {
                if self.gpu_buffers.is_none() || self.gpu_dirty {
                    self.ensure_gpu_uploaded()?;
                } else if !uploads.is_empty() {
                    self.scatter_obstacle_uploads(&uploads)?;
                }
            }
        }
        self.coupling_stats.obstacle_uploads += 1;
        report.obstacle_count = self.cpu_obstacle_count();
        Ok(report)
    }

    /// Drain the oldest one-frame-late impulse batch from the coupling ring (`gpu_physics.take_impulses`).
    ///
    /// Impulses emitted during producing frame `F` are withheld while still on frame `F` and
    /// returned once the simulation has advanced by at least one frame (`frame_counter >= F + 2`).
    /// Calling `take_impulses` never mutates `world`; applying impulses is the game's explicit choice.
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::LockstepRefused`] on lockstep worlds or
    /// [`GpuPhysicsError::ComputeUnavailable`] if GPU staging readback fails.
    pub fn take_impulses(&mut self, world: &World) -> Result<ImpulseBatch, GpuPhysicsError> {
        self.check_lockstep(world)?;
        #[cfg(feature = "experimental_gpu_physics")]
        self.drain_ready_gpu_impulses_internal()?;
        let promoted = self.impulse_ring.promote_ready(self.frame_counter);
        self.coupling_stats.total_impulses_received += promoted;
        Ok(self.impulse_ring.take_next_ready(self.frame_counter))
    }

    /// Apply one-frame-late GPU kinematic impulses to a `Mode::Fast` core [`World`].
    ///
    /// - On any lockstep world (`Mode::Strict`, `regia_detsim`, or partner-game authoritative sim),
    ///   returns [`GpuPhysicsError::LockstepRefused`] without modifying `world`.
    /// - If any record was produced in the current step (`frame_counter < rec.frame + 2`),
    ///   returns [`GpuPhysicsError::ResultsNotReady`] without modifying `world`.
    /// - Generation mismatches are dropped and counted in `dropped_stale` without modifying `world`.
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::LockstepRefused`] or [`GpuPhysicsError::ResultsNotReady`].
    pub fn apply_gpu_impulses(
        &mut self,
        world: &mut World,
        records: &[CpuImpulse],
    ) -> Result<ApplyImpulsesReport, GpuPhysicsError> {
        let report = apply_gpu_impulses_to_world(world, self.authority, self.frame_counter, records)?;
        self.coupling_stats.total_impulses_applied += u64::from(report.applied);
        self.coupling_stats.total_impulses_dropped_stale += u64::from(report.dropped_stale);
        self.host.dropped_stale_records += u64::from(report.dropped_stale);
        Ok(report)
    }

    /// Stage a synthetic impulse batch for the producing frame `batch.frame` (used by CPU fallback
    /// mode and unit tests to exercise the exact one-frame-late ring contract).
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::LockstepRefused`] on lockstep worlds.
    pub fn stage_impulse_batch(&mut self, world: &World, batch: ImpulseBatch) -> Result<(), GpuPhysicsError> {
        self.check_lockstep(world)?;
        self.impulse_ring.push_pending(batch);
        Ok(())
    }

    /// Advance the tier-1 frame clock by one frame without running a physics solve step,
    /// promoting one-frame-late GPU impulse staging buffers and making frame-N query tokens
    /// ready on frame N+1.
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::LockstepRefused`] on lockstep worlds or
    /// [`GpuPhysicsError::ComputeUnavailable`] if GPU staging readback fails.
    pub fn advance_frame(&mut self, world: &World) -> Result<u64, GpuPhysicsError> {
        self.check_lockstep(world)?;
        self.frame_counter = self.frame_counter.saturating_add(1);
        #[cfg(feature = "experimental_gpu_physics")]
        self.drain_ready_gpu_impulses_internal()?;
        let promoted = self.impulse_ring.promote_ready(self.frame_counter);
        self.coupling_stats.total_impulses_received += promoted;
        Ok(self.frame_counter)
    }

    /// Benchmarks uploading all registered CPU kinematic obstacles into GPU SoA buffers (GPU
    /// compute-pass timestamps) plus reading back the GPU impulse ring.
    ///
    /// # Errors
    ///
    /// Returns `LockstepRefused`, `ComputeUnavailable`, or `BodyCap`.
    #[cfg(feature = "experimental_gpu_physics")]
    pub fn bench_upload_obstacles_and_readback_impulses(
        &mut self,
        world: &World,
    ) -> Result<CouplingTimingReport, GpuPhysicsError> {
        self.check_lockstep(world)?;
        if self.effective_mode != GpuPhysicsMode::Gpu || self.device.is_none() {
            return Err(GpuPhysicsError::ComputeUnavailable);
        }
        if self.gpu_buffers.is_none() || self.gpu_dirty {
            self.ensure_gpu_uploaded()?;
        }
        self.ensure_broadphase_ready()?;
        self.ensure_narrow_solve_ready()?;
        let active_bodies = u32::try_from(self.host.len()).map_err(|_| GpuPhysicsError::BodyCap)?;
        self.ensure_broadphase_buffers(64, 64)?;
        let max_imp = active_bodies.saturating_mul(4).max(64);
        self.ensure_narrow_solve_buffers(64, max_imp)?;
        self.ensure_coupling_ready()?;

        let mut uploads = Vec::with_capacity(self.host.cpu_obstacle_count());
        for slot in 0..self.host.side_table.len() {
            let slot_u32 = slot as u32;
            if self.host.slot_ownership(slot_u32) != Some(SlotOwnership::CpuObstacle) {
                continue;
            }
            if let Some(key) = self.host.side_table.body_at_slot(slot_u32)
                && let Some(pose) = world.body_obstacle_pose(key.id, key.generation)
            {
                self.host.write_obstacle_pose_to_slot(slot, pose);
                uploads.push(self.build_obstacle_upload(slot_u32));
            }
        }
        let (Some(dev), Some(bodies), Some(ns), Some(cp)) = (
            self.device.as_ref(),
            self.gpu_buffers.as_ref(),
            self.narrow_solve_buffers.as_ref(),
            self.coupling_pipe.as_mut(),
        ) else {
            return Err(GpuPhysicsError::ComputeUnavailable);
        };
        cp.bench_upload_and_readback(dev, bodies, ns, active_bodies, &uploads)
    }

    // -----------------------------------------------------------------------
    // Batched non-authoritative GPU queries & hashed CPU ray guard (spec § 6)
    // -----------------------------------------------------------------------

    /// Submit a batched ray-cast query against the latest completed BVH (`gpu_physics.cast_rays`).
    ///
    /// Returns a [`QueryToken`] whose results become readable on frame N+1 via
    /// [`Self::take_results`]. Calling `take_results` on the submission frame returns
    /// [`GpuPhysicsError::ResultsNotReady`].
    ///
    /// # Errors
    ///
    /// Returns `LockstepRefused`, `BadParams`, `BodyCap`, or `ComputeUnavailable`.
    pub fn cast_rays(&mut self, world: &World, rays: &[RayQuery]) -> Result<QueryToken, GpuPhysicsError> {
        self.check_lockstep(world)?;
        let _span = tracing::info_span!("phys_gpu.cast_rays", count = rays.len()).entered();
        let gpu_rays: Vec<_> = rays
            .iter()
            .map(|r| r.to_gpu_record())
            .collect::<Result<Vec<_>, _>>()?;
        let ready_frame = self.frame_counter.saturating_add(1);

        #[cfg(feature = "experimental_gpu_physics")]
        if self.effective_mode == GpuPhysicsMode::Gpu && self.device.is_some() {
            self.ensure_query_ready(world)?;
            let active_bodies = u32::try_from(self.host.len()).map_err(|_| GpuPhysicsError::BodyCap)?;
            let epoch = self.query_epoch;
            let (Some(dev), Some(bodies), Some(bp), Some(static_bvh), Some(static_prims), Some(qp)) = (
                self.device.as_ref(),
                self.gpu_buffers.as_ref(),
                self.broadphase_buffers.as_ref(),
                self.static_bvh_gpu.as_ref(),
                self.static_prim_gpu.as_ref(),
                self.query_pipe.as_mut(),
            ) else {
                return Err(GpuPhysicsError::ComputeUnavailable);
            };
            let pending = qp.submit_rays(
                QueryGpuContext {
                    device: dev,
                    host: &self.host,
                    bodies,
                    bp,
                    static_bvh: Some(static_bvh),
                    static_prims: Some(static_prims),
                    active_bodies,
                    epoch,
                },
                &gpu_rays,
            )?;
            self.gpu_query_count = self.gpu_query_count.saturating_add(rays.len() as u64);
            return Ok(self
                .query_tokens
                .insert(ready_frame, PendingQueryData::GpuStaging(pending)));
        }

        let _ = gpu_rays;
        let hits = ray_batch_oracle(&self.host, &self.static_bvh_host, &self.static_prims_host, rays);
        Ok(self
            .query_tokens
            .insert(ready_frame, PendingQueryData::ReadyCpu(QueryResults::Rays(hits))))
    }

    /// Submit a batched shape-cast query against the latest completed BVH
    /// (`gpu_physics.shape_cast_batch`). Results are available on frame N+1.
    ///
    /// # Errors
    ///
    /// Returns `LockstepRefused`, `BadParams`, `BodyCap`, or `ComputeUnavailable`.
    pub fn shape_cast_batch(
        &mut self,
        world: &World,
        casts: &[ShapeCastQuery],
    ) -> Result<QueryToken, GpuPhysicsError> {
        self.check_lockstep(world)?;
        let _span = tracing::info_span!("phys_gpu.shape_cast_batch", count = casts.len()).entered();
        let gpu_casts: Vec<_> = casts
            .iter()
            .map(|c| c.to_gpu_record())
            .collect::<Result<Vec<_>, _>>()?;
        let ready_frame = self.frame_counter.saturating_add(1);

        #[cfg(feature = "experimental_gpu_physics")]
        if self.effective_mode == GpuPhysicsMode::Gpu && self.device.is_some() {
            self.ensure_query_ready(world)?;
            let active_bodies = u32::try_from(self.host.len()).map_err(|_| GpuPhysicsError::BodyCap)?;
            let epoch = self.query_epoch;
            let (Some(dev), Some(bodies), Some(bp), Some(static_bvh), Some(static_prims), Some(qp)) = (
                self.device.as_ref(),
                self.gpu_buffers.as_ref(),
                self.broadphase_buffers.as_ref(),
                self.static_bvh_gpu.as_ref(),
                self.static_prim_gpu.as_ref(),
                self.query_pipe.as_mut(),
            ) else {
                return Err(GpuPhysicsError::ComputeUnavailable);
            };
            let pending = qp.submit_shape_casts(
                QueryGpuContext {
                    device: dev,
                    host: &self.host,
                    bodies,
                    bp,
                    static_bvh: Some(static_bvh),
                    static_prims: Some(static_prims),
                    active_bodies,
                    epoch,
                },
                &gpu_casts,
            )?;
            self.gpu_query_count = self.gpu_query_count.saturating_add(casts.len() as u64);
            return Ok(self
                .query_tokens
                .insert(ready_frame, PendingQueryData::GpuStaging(pending)));
        }

        let _ = gpu_casts;
        let hits = shape_cast_batch_oracle(&self.host, &self.static_bvh_host, &self.static_prims_host, casts);
        Ok(self.query_tokens.insert(
            ready_frame,
            PendingQueryData::ReadyCpu(QueryResults::ShapeCasts(hits)),
        ))
    }

    /// Submit a batched AABB/sphere overlap query against the latest completed BVH
    /// (`gpu_physics.overlap_batch`). Results are available on frame N+1.
    ///
    /// # Errors
    ///
    /// Returns `LockstepRefused`, `BadParams`, `BodyCap`, or `ComputeUnavailable`.
    pub fn overlap_batch(
        &mut self,
        world: &World,
        queries: &[OverlapQuery],
    ) -> Result<QueryToken, GpuPhysicsError> {
        self.check_lockstep(world)?;
        let _span = tracing::info_span!("phys_gpu.overlap_batch", count = queries.len()).entered();
        let mut gpu_overlaps = Vec::with_capacity(queries.len());
        let mut out_offsets = Vec::with_capacity(queries.len());
        let mut payload_words = 0u32;
        for q in queries {
            let rec = q.to_gpu_record(payload_words)?;
            out_offsets.push((payload_words, q.max_hits));
            payload_words = payload_words
                .checked_add(q.max_hits)
                .ok_or(GpuPhysicsError::BodyCap)?;
            gpu_overlaps.push(rec);
        }
        let ready_frame = self.frame_counter.saturating_add(1);

        #[cfg(feature = "experimental_gpu_physics")]
        if self.effective_mode == GpuPhysicsMode::Gpu && self.device.is_some() {
            self.ensure_query_ready(world)?;
            let active_bodies = u32::try_from(self.host.len()).map_err(|_| GpuPhysicsError::BodyCap)?;
            let epoch = self.query_epoch;
            let (Some(dev), Some(bodies), Some(bp), Some(qp)) = (
                self.device.as_ref(),
                self.gpu_buffers.as_ref(),
                self.broadphase_buffers.as_ref(),
                self.query_pipe.as_mut(),
            ) else {
                return Err(GpuPhysicsError::ComputeUnavailable);
            };
            let pending = qp.submit_overlaps(
                QueryGpuContext {
                    device: dev,
                    host: &self.host,
                    bodies,
                    bp,
                    static_bvh: None,
                    static_prims: None,
                    active_bodies,
                    epoch,
                },
                &gpu_overlaps,
                out_offsets,
                payload_words,
            )?;
            self.gpu_query_count = self.gpu_query_count.saturating_add(queries.len() as u64);
            return Ok(self
                .query_tokens
                .insert(ready_frame, PendingQueryData::GpuStaging(pending)));
        }

        let _ = (gpu_overlaps, out_offsets, payload_words);
        let hits = overlap_batch_oracle(&self.host, queries);
        Ok(self.query_tokens.insert(
            ready_frame,
            PendingQueryData::ReadyCpu(QueryResults::Overlaps(hits)),
        ))
    }

    /// Consume a [`QueryToken`] and read its completed [`QueryResults`] (`gpu_physics.take_results`).
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::LockstepRefused`] on lockstep worlds,
    /// [`GpuPhysicsError::ResultsNotReady`] when called on the submission frame, or
    /// [`GpuPhysicsError::UnknownToken`] for forged or already-consumed tokens.
    pub fn take_results(
        &mut self,
        world: &World,
        token: &QueryToken,
    ) -> Result<QueryResults, GpuPhysicsError> {
        self.check_lockstep(world)?;
        let pending = self.query_tokens.check_and_take(token, self.frame_counter)?;
        match pending {
            PendingQueryData::ReadyCpu(res) => Ok(res),
            #[cfg(feature = "experimental_gpu_physics")]
            PendingQueryData::GpuStaging(gpu_pending) => {
                let Some(dev) = self.device.as_ref() else {
                    return Err(GpuPhysicsError::ComputeUnavailable);
                };
                GpuQueryPipeline::readback_pending(dev, &self.host, gpu_pending)
            }
        }
    }

    /// Cast a deterministic / hashed ray strictly on the CPU `regia_phys_core::World` without
    /// touching GPU buffers or incrementing [`Self::gpu_query_count`] (spec 146 § 1, § 6).
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::BadParams`] if the ray is invalid.
    pub fn cast_ray_hashed(
        &self,
        world: &World,
        ray: RayQuery,
    ) -> Result<Option<regia_phys_core::query::unified::QueryHit>, GpuPhysicsError> {
        cast_ray_on_cpu_core(world, ray)
    }

    /// Routes a ray according to [`QueryRouting`]: [`QueryRouting::AuthoritativeHashed`] (and any
    /// lockstep world) always executes on the CPU core with zero GPU dispatches; non-authoritative
    /// GPU routing submits via [`Self::cast_rays`].
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::BadParams`] for invalid rays, or [`GpuPhysicsError::LockstepRefused`]
    /// if non-authoritative GPU routing is requested on a lockstep world.
    pub fn route_ray(
        &mut self,
        world: &World,
        ray: RayQuery,
        routing: QueryRouting,
    ) -> Result<Result<Option<regia_phys_core::query::unified::QueryHit>, QueryToken>, GpuPhysicsError> {
        match routing {
            QueryRouting::AuthoritativeHashed => Ok(Ok(self.cast_ray_hashed(world, ray)?)),
            QueryRouting::NonAuthoritativeGpu => {
                let token = self.cast_rays(world, &[ray])?;
                Ok(Err(token))
            }
        }
    }

    /// Benchmarks a GPU ray batch using hardware compute-pass timestamps (readback excluded from
    /// `gpu_ms` and measured separately as `readback_ms`).
    ///
    /// # Errors
    ///
    /// Returns `LockstepRefused`, `BadParams`, `BodyCap`, or `ComputeUnavailable`.
    #[cfg(feature = "experimental_gpu_physics")]
    pub fn bench_ray_batch(
        &mut self,
        world: &World,
        rays: &[RayQuery],
    ) -> Result<(QueryTimingReport, Vec<Option<RayHit>>), GpuPhysicsError> {
        self.check_lockstep(world)?;
        if self.effective_mode != GpuPhysicsMode::Gpu || self.device.is_none() {
            return Err(GpuPhysicsError::ComputeUnavailable);
        }
        let gpu_rays: Vec<_> = rays
            .iter()
            .map(|r| r.to_gpu_record())
            .collect::<Result<Vec<_>, _>>()?;
        self.ensure_query_ready(world)?;
        let active_bodies = u32::try_from(self.host.len()).map_err(|_| GpuPhysicsError::BodyCap)?;
        let epoch = self.query_epoch;
        let (Some(dev), Some(bodies), Some(bp), Some(static_bvh), Some(static_prims), Some(qp)) = (
            self.device.as_ref(),
            self.gpu_buffers.as_ref(),
            self.broadphase_buffers.as_ref(),
            self.static_bvh_gpu.as_ref(),
            self.static_prim_gpu.as_ref(),
            self.query_pipe.as_mut(),
        ) else {
            return Err(GpuPhysicsError::ComputeUnavailable);
        };
        let res = qp.bench_rays_timed(
            QueryGpuContext {
                device: dev,
                host: &self.host,
                bodies,
                bp,
                static_bvh: Some(static_bvh),
                static_prims: Some(static_prims),
                active_bodies,
                epoch,
            },
            &gpu_rays,
        )?;
        self.gpu_query_count = self.gpu_query_count.saturating_add(rays.len() as u64);
        Ok(res)
    }

    #[cfg(feature = "experimental_gpu_physics")]
    fn build_obstacle_upload(&self, slot: u32) -> GpuObstacleUpload {
        let idx = slot as usize;
        let pos = self.host.position[idx].data;
        let ori = self.host.orientation[idx].data;
        let lin = self.host.linear_velocity[idx].data;
        let ang = self.host.angular_velocity[idx].data;
        let aabb = self.host.aabb[idx];
        GpuObstacleUpload {
            pos_slot: [pos[0], pos[1], pos[2], f32::from_bits(slot)],
            orientation: ori,
            linear_velocity: [lin[0], lin[1], lin[2], 0.0],
            angular_velocity: [ang[0], ang[1], ang[2], 0.0],
            aabb_min: [aabb.min[0], aabb.min[1], aabb.min[2], 0.0],
            aabb_max: [aabb.max[0], aabb.max[1], aabb.max[2], 0.0],
        }
    }

    #[cfg(feature = "experimental_gpu_physics")]
    fn ensure_coupling_ready(&mut self) -> Result<(), GpuPhysicsError> {
        let Some(dev) = self.device.as_ref() else {
            return Err(GpuPhysicsError::ComputeUnavailable);
        };
        if self.coupling_pipe.is_none() {
            self.coupling_pipe = Some(GpuCouplingPipeline::new(dev)?);
        }
        Ok(())
    }

    #[cfg(feature = "experimental_gpu_physics")]
    fn scatter_obstacle_uploads(&mut self, uploads: &[GpuObstacleUpload]) -> Result<(), GpuPhysicsError> {
        self.ensure_coupling_ready()?;
        let active_bodies = u32::try_from(self.host.len()).map_err(|_| GpuPhysicsError::BodyCap)?;
        let (Some(dev), Some(bodies), Some(cp)) = (
            self.device.as_ref(),
            self.gpu_buffers.as_ref(),
            self.coupling_pipe.as_mut(),
        ) else {
            return Err(GpuPhysicsError::ComputeUnavailable);
        };
        cp.upload_obstacles(dev, bodies, active_bodies, uploads)
    }

    #[cfg(feature = "experimental_gpu_physics")]
    fn drain_ready_gpu_impulses_internal(&mut self) -> Result<(), GpuPhysicsError> {
        let (Some(dev), Some(cp)) = (self.device.as_ref(), self.coupling_pipe.as_mut()) else {
            return Ok(());
        };
        let batches = cp.drain_ready_impulses(dev, self.frame_counter)?;
        for batch in batches {
            self.coupling_stats.total_impulses_received += batch.impulses.len() as u64;
            self.impulse_ring.push_ready(batch);
        }
        Ok(())
    }

    #[cfg(feature = "experimental_gpu_physics")]
    fn ensure_query_ready(&mut self, world: &World) -> Result<(), GpuPhysicsError> {
        if self.gpu_buffers.is_none() || self.gpu_dirty {
            self.ensure_gpu_uploaded()?;
        }
        self.ensure_broadphase_ready()?;
        self.ensure_narrow_solve_ready()?;
        let active_bodies = u32::try_from(self.host.len()).map_err(|_| GpuPhysicsError::BodyCap)?;
        if self.query_pipe.is_none() {
            let Some(dev) = self.device.as_ref() else {
                return Err(GpuPhysicsError::ComputeUnavailable);
            };
            self.query_pipe = Some(GpuQueryPipeline::new(dev)?);
        }
        if active_bodies >= 2 && (self.query_bvh_stale || self.broadphase_buffers.is_none()) {
            let _ = self.dispatch_broadphase(world, BroadphaseConfig::default())?;
            self.query_bvh_stale = false;
            self.query_epoch = self.query_epoch.saturating_add(1);
            if let Some(qp) = self.query_pipe.as_mut() {
                qp.invalidate_packed();
            }
        } else if self.broadphase_buffers.is_none() {
            self.ensure_broadphase_buffers(64, 64)?;
            self.query_bvh_stale = false;
        }
        Ok(())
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
