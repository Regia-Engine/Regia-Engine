// SPDX-License-Identifier: MPL-2.0
//! Uniform blocks of the compute passes (`docs/specs/146-gpu-physics.md` § 3, § 4; ADR-15690).
//!
//! The blocks compile without the `experimental_gpu_physics` feature, so the shader contract check
//! (`cargo xtask check-shaders`, ADR-3002) compares their size and field offsets with the WGSL
//! structs in a default build. Only the feature-gated pipelines fill and upload them.

/// Parameters of the broadphase passes (`BroadphaseParams` in `broadphase_morton.wgsl`,
/// `broadphase_tree.wgsl`, `broadphase_traverse.wgsl` and `broadphase_static.wgsl`).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct BroadphaseUniform {
    /// Active body slots.
    pub n: u32,
    /// Capacity of the dynamic pair list.
    pub max_pairs: u32,
    /// Word of the counter buffer that receives `n`.
    pub count_index: u32,
    /// Internal nodes of the body tree (`n - 1`, `0` with fewer than two bodies).
    pub n_internal: u32,
    /// Capacity of the static pair list.
    pub max_static_pairs: u32,
    /// Nodes of the static tree; `0` skips the static pass.
    pub static_node_count: u32,
    /// Refit rounds that run as one dispatch per tree level.
    pub refit_par_rounds: u32,
    /// Last refit round; a single workgroup runs the rounds after `refit_par_rounds`.
    pub refit_end_round: u32,
    /// Lower corner of the box that Morton codes quantize (`w` unused).
    pub scene_min: [f32; 4],
    /// Upper corner of the box that Morton codes quantize (`w` unused).
    pub scene_max: [f32; 4],
}

/// Work split of the radix sort (`SortUniform` in `broadphase_sort.wgsl`).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct SortUniform {
    /// Keys to sort.
    pub n: u32,
    /// Workgroups per sort pass.
    pub num_tg: u32,
    /// Key blocks per workgroup.
    pub blocks_per_tg: u32,
    /// Leading workgroups that take one more block.
    pub extra_tg: u32,
}

/// One value per dispatch, selected with a dynamic offset (`PassShiftUniform` in
/// `broadphase_sort.wgsl`, `RefitPassParams` in `broadphase_tree.wgsl`, `PassIndexUniform` in the
/// solver passes).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct PassValueUniform {
    /// Digit shift in bits, 1-based refit round, or the round, color or flag word of a solver pass.
    pub value: u32,
    /// Padding to 16 bytes.
    pub _pad0: u32,
    /// Padding to 16 bytes.
    pub _pad1: u32,
    /// Padding to 16 bytes.
    pub _pad2: u32,
}

impl PassValueUniform {
    /// The block that carries `value`, with zeroed padding.
    #[must_use]
    pub const fn new(value: u32) -> Self {
        Self {
            value,
            _pad0: 0,
            _pad1: 0,
            _pad2: 0,
        }
    }
}

/// Parameters of the narrowphase, coloring and solver passes (`NarrowSolveUniform` in every
/// `narrow_solve/*.wgsl`).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct NarrowSolveUniform {
    /// Active body slots.
    pub body_count: u32,
    /// Capacity of the contact manifold buffer.
    pub max_manifolds: u32,
    /// Capacity of the impulse record buffer.
    pub max_impulses: u32,
    /// Gauss-Seidel colors; contacts beyond them run in the Jacobi pass.
    pub max_gs_colors: u32,
    /// Substep length in seconds.
    pub h: f32,
    /// Reciprocal of `h`.
    pub inv_h: f32,
    /// XPBD contact compliance (`0` for hard contact).
    pub compliance: f32,
    /// Coulomb friction coefficient.
    pub friction: f32,
    /// `1` when the poses already include this substep's integrate pass, else `0`.
    pub post_integrate: u32,
    /// Frame length in seconds.
    pub frame_dt: f32,
    /// Low word of the frame number stamped on impulse records.
    pub frame_lo: u32,
    /// High word of the frame number stamped on impulse records.
    pub frame_hi: u32,
    /// Capacity of the dynamic pair list.
    pub max_dyn_pairs: u32,
    /// Capacity of the static pair list.
    pub max_static_pairs: u32,
    /// Nodes of the static tree.
    pub static_node_count: u32,
    /// Padding to 64 bytes.
    pub _pad0: u32,
}

/// Parameters of the query body packing pass (`PackBodiesParams` in `pack_bodies.wgsl`).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct PackBodiesParams {
    /// Active body slots to pack.
    pub body_count: u32,
    /// Padding to 16 bytes.
    pub _pad0: u32,
    /// Padding to 16 bytes.
    pub _pad1: u32,
    /// Padding to 16 bytes.
    pub _pad2: u32,
}

/// Parameters of one query batch (`QueryParams` in every `query_*.wgsl`).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct QueryParams {
    /// Queries in the batch.
    pub query_count: u32,
    /// Active body slots.
    pub body_count: u32,
    /// Internal nodes of the body tree.
    pub n_internal: u32,
    /// Nodes of the static tree (`0` when the batch has no static pass).
    pub static_node_count: u32,
    /// Words of the per-query headers in front of the hit list (overlap batches, `0` otherwise).
    pub out_header_words: u32,
    /// Words of the output buffer (overlap batches, `0` otherwise).
    pub out_total_words: u32,
    /// Padding to 32 bytes.
    pub _pad0: u32,
    /// Padding to 32 bytes.
    pub _pad1: u32,
}

/// Parameters of the integrate pass (`IntegrateParams` in `integrate.wgsl`).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct IntegrateUniform {
    /// Active body slots.
    pub body_count: u32,
    /// Substep length in seconds.
    pub h: f32,
    /// Reciprocal of the frame length, which bounds the angular speed.
    pub inv_dt: f32,
    /// Linear speed cap in meters per second.
    pub max_linear_speed: f32,
    /// Gravity in meters per second squared (`w` unused).
    pub gravity: [f32; 4],
}

/// Parameters of the sleep pass (`SleepParams` in `sleep.wgsl`).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct SleepUniform {
    /// Active body slots.
    pub body_count: u32,
    /// Frame length in seconds.
    pub dt: f32,
    /// Seconds of rest before a body sleeps.
    pub time_to_sleep: f32,
    /// `1` when the world allows sleeping, else `0`.
    pub world_enable_sleep: u32,
}

/// Parameters of the kinematic obstacle upload pass (`ObstacleUploadParams` in
/// `coupling_upload.wgsl`).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct ObstacleUploadParams {
    /// Obstacle records in the upload.
    pub upload_count: u32,
    /// Active body slots; records for other slots are skipped.
    pub body_count: u32,
    /// Padding to 16 bytes.
    pub _pad0: u32,
    /// Padding to 16 bytes.
    pub _pad1: u32,
}

const _: () = {
    assert!(core::mem::size_of::<BroadphaseUniform>() == 64);
    assert!(core::mem::size_of::<SortUniform>() == 16);
    assert!(core::mem::size_of::<PassValueUniform>() == 16);
    assert!(core::mem::size_of::<NarrowSolveUniform>() == 64);
    assert!(core::mem::size_of::<PackBodiesParams>() == 16);
    assert!(core::mem::size_of::<QueryParams>() == 32);
    assert!(core::mem::size_of::<IntegrateUniform>() == 32);
    assert!(core::mem::size_of::<SleepUniform>() == 16);
    assert!(core::mem::size_of::<ObstacleUploadParams>() == 16);
};
