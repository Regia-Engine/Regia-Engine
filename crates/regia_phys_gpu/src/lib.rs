// SPDX-License-Identifier: MPL-2.0
//! Non-authoritative tier-1 GPU physics (`docs/specs/146-gpu-physics.md`, ADR-15690).
//!
//! Tier 1 steps debris, props, and loose dynamic bodies on top of a `regia_phys_core`
//! [`regia_phys_core::Mode::Fast`] store. Lockstep worlds (`Mode::Strict`, `regia_detsim`, and
//! partner-game authoritative sims) are refused with [`GpuPhysicsError::LockstepRefused`] before
//! any GPU buffer is allocated. GPU poses and sleep state never enter `StateHash` or `DetState`.
//!
//! The GPU backend lives behind the `experimental_gpu_physics` feature (off by default). Without
//! that feature, the crate's GPU module is not compiled into the default `regia` binary.

pub mod agent;
pub mod broadphase;
pub mod coupling;
pub mod error;
pub mod fallback;
#[cfg(feature = "experimental_gpu_physics")]
pub mod gpu;
pub mod guard;
pub mod layout;
pub mod narrow_solve;
pub mod oracle;
pub mod picker;
pub mod queries;
#[cfg(feature = "experimental_gpu_physics")]
pub mod render_bridge;
#[cfg(all(test, feature = "experimental_gpu_physics"))]
mod shader_contract;
pub mod tier;
pub mod uniforms;

pub use broadphase::oracle::{
    BroadphaseAabb, CpuLbvhOutput, brute_pairs, brute_static_pairs, center_bounds_from_positions,
    compute_soa_aabbs, cpu_lbvh_broadphase, cpu_static_broadphase, morton_code, quantize_axis,
    spike_scattered_soa, sweep_pairs,
};
pub use broadphase::static_bvh::{
    GpuStaticBvhNode, GpuStaticProxy, GpuStaticTriangle, StaticBvhHostData, StaticUploadReport,
};
pub use broadphase::{
    BROADPHASE_STAGE_NAMES, BroadphaseConfig, BroadphaseFlags, BroadphaseResult, BroadphaseStageTimes,
    BroadphaseStepOutput, BroadphaseTimingSource, DEFAULT_REFIT_ROUNDS, FLAG_PAIR_OVERFLOW,
    FLAG_REFIT_INCOMPLETE, FLAG_STACK_OVERFLOW, LEAF_BIT, MAX_LBVH_BODIES, STATIC_NODE_STRIDE,
    STATIC_PROXY_BODY, STATIC_PROXY_STRIDE, STATIC_PROXY_TRIANGLE, STATIC_TRIANGLE_STRIDE, StaticPair,
    TRAVERSAL_STACK_DEPTH,
};
pub use coupling::{
    ApplyImpulsesReport, CouplingStats, CouplingTimingReport, CpuImpulse, DEFAULT_IMPULSE_RING_FRAMES,
    GpuObstacleUpload, ImpulseBatch, ImpulseRing, OBSTACLE_UPLOAD_STRIDE, ObstacleSyncReport,
    apply_gpu_impulses,
};
pub use error::{ALL_ERROR_CODES, GpuPhysicsError};
pub use fallback::{FrameStepOutcome, TierFrameStats};
pub use guard::{
    GpuPhysicsMode, GpuPhysicsStatus, PickerConfig, REASON_COMPUTE_UNAVAILABLE, REASON_FORCED,
    REASON_LOCKSTEP_REFUSED, REASON_OVER_BUDGET, REASON_PLATFORM_DEFAULT, RequestedMode, SOLVER_NAME,
    WorldAuthority, WorldAuthorityFlags,
};
pub use layout::{
    AABB_STRIDE, ANGULAR_VELOCITY_STRIDE, BODY_TYPE_DYNAMIC, BODY_TYPE_KINEMATIC, BodyKey, BodySlotTable,
    CONVEX_VERTEX_STRIDE, DYNAMICS_STRIDE, EXTRA_FLAG_ALLOW_FAST_ROTATION, EXTRA_FLAG_IS_BULLET,
    EXTRA_FLAG_MOTION_LOCKS_SHIFT, FLAGS_STRIDE, GpuAabb, GpuDynamics, GpuFlags, GpuInvMassInertia, GpuQuat,
    GpuShapeRecord, GpuSleep, GpuVec4, INV_MASS_INERTIA_STRIDE, INVALID_GPU_SLOT, LINEAR_VELOCITY_STRIDE,
    MAX_CONVEX_VERTICES, ORIENTATION_STRIDE, ObstacleSlotOutcome, POSITION_STRIDE, SHAPE_KIND_BOX,
    SHAPE_KIND_CAPSULE, SHAPE_KIND_CONVEX, SHAPE_KIND_SPHERE, SHAPE_STRIDE, SLEEP_FLAG_WAKE_KINEMATIC,
    SLEEP_FLAG_WAKE_NEIGHBOR, SLEEP_STATE_ASLEEP, SLEEP_STATE_AWAKE, SLEEP_STRIDE, SlotOwnership,
    SoaHostBuffers, SyncReport, WAKE_FLAG_AWAKE_NEIGHBOR, WAKE_FLAG_KINEMATIC_MOVED,
};
pub use narrow_solve::oracle::{
    CpuColoringOutput, XpbdBodyState, XpbdPointConstraint, XpbdPointOutput, apply_post_solve_pose,
    color_contacts_oracle, compute_contact_bias, kinematic_recovery_speed, narrowphase_pair_oracle,
    narrowphase_static_oracle, pair_priority, solve_contact_point_xpbd, solve_cpu_xpbd_oracle,
};
pub use narrow_solve::{
    CONTACT_MANIFOLD_STRIDE, DEFAULT_CONTACT_FRICTION, DEFAULT_SOLVER_ITERATIONS, DirectSolveInput,
    FullFrameTimes, GpuContactManifold, GpuImpulseRecord, GpuStaticPrim, IMPULSE_RECORD_STRIDE,
    KINEMATIC_RECOVERY_MAX_SPEED, KINEMATIC_RECOVERY_RATE, KINEMATIC_RECOVERY_SLOP_M, MANIFOLD_COLOR_MASK,
    MANIFOLD_COLOR_SHIFT, MANIFOLD_FLAG_KINEMATIC_A, MANIFOLD_FLAG_KINEMATIC_B, MANIFOLD_FLAG_STATIC_B,
    MANIFOLD_RECOVERY_SPEED_SHIFT, MANIFOLD_UNCOLORED, MAX_MANIFOLD_POINTS, MAX_SOLVE_ULP,
    MAX_SUPPORTED_GS_COLORS, NarrowSolveReadback, NarrowSolveStageTimes, STACK_HEIGHT_BAND_M,
    STATIC_PRIM_BOX, STATIC_PRIM_CAPSULE, STATIC_PRIM_HALF_SPACE, STATIC_PRIM_SPHERE, STATIC_PRIM_STRIDE,
    STATIC_PRIM_TRIANGLE, SolverConfig, SolverTimingSource, build_static_primitives,
};
pub use oracle::{
    IntegrateBodyInput, IntegrateBodyOutput, IntegrateStepParams, MAX_INTEGRATE_ULP, SleepBodyInput,
    SleepBodyOutput, SleepStepParams, integrate_body_oracle, sleep_body_oracle, ulp_distance_f32,
};
pub use picker::{
    ALL_PLATFORMS, AdapterBackend, AdapterDeviceType, AdapterProbe, BASELINE_MIN_STORAGE_BUFFERS,
    BASELINE_MIN_WORKGROUP_INVOCATIONS, DeviceMeasurement, GpuPhysicsConfig, GpuPhysicsPlatform, HostOs,
    MEASURED_DEVICES, PickerDecision, PlatformPickerTable, PlatformRow, ShaderPipelineVariant,
    classify_platform, evaluate_picker,
};
pub use queries::oracle::{overlap_batch_oracle, ray_batch_oracle, shape_cast_batch_oracle};
pub use queries::{
    DEFAULT_MAX_OVERLAP_HITS, GpuOverlapQuery, GpuQueryBody, GpuRayHit, GpuRayQuery, GpuShapeCastQuery,
    MAX_OVERLAP_HITS_CAP, MAX_PENDING_QUERY_TOKENS, OVERLAP_QUERY_STRIDE, OverlapHit, OverlapQuery,
    OverlapVolume, QUERY_BODY_STRIDE, QueryBatchKind, QueryHitSource, QueryResults, QueryRouting, QueryShape,
    QueryTimingReport, QueryToken, RAY_HIT_STRIDE, RAY_QUERY_STRIDE, RayHit, RayQuery,
    SHAPE_CAST_QUERY_STRIDE, ShapeCastQuery, cast_ray_on_cpu_core,
};
pub use tier::GpuPhysicsTier;
