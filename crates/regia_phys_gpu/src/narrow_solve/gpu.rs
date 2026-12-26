// SPDX-License-Identifier: MPL-2.0
//! wgpu narrowphase, Luby/Jones-Plassmann contact graph coloring, and XPBD colored Gauss-Seidel /
//! Jacobi-overflow compute pipelines (`docs/specs/146-gpu-physics.md` § 2, § 4 items 3–4, § 5;
//! ADR-15690, ADR-15786).
//!
//! All pipelines stay within WebGPU baseline limits:
//! - `f32` and `u32` only (no 64-bit integers, no 64-bit atomics, no required subgroups).
//! - At most 8 storage buffers per compute stage.
//! - Workgroup size 64 (`<= 256` invocations).
//! - Direct grid-stride compute dispatch with GPU-side count/flag early-out (avoiding indirect
//!   dispatch validation shader overhead while leaving untrusted broadphase frames untouched).

use std::sync::atomic::{AtomicU64, Ordering};

use regia_vfx::GpuTimer;
use wgpu::util::DeviceExt;

use crate::broadphase::gpu::{
    BroadphaseDispatchParams, GpuBroadphaseBuffers, GpuBroadphasePipeline, GpuStaticBvhBuffers,
};
use crate::broadphase::{BroadphaseConfig, BroadphaseFlags};
use crate::error::GpuPhysicsError;
use crate::gpu::{GpuBodyBuffers, GpuPhysicsDevice};
use crate::layout::{DYNAMICS_STRIDE, GpuDynamics, SoaHostBuffers};
use crate::narrow_solve::{
    CONTACT_MANIFOLD_STRIDE, DirectSolveInput, FullFrameTimes, GpuContactManifold, GpuImpulseRecord,
    GpuStaticPrim, IMPULSE_RECORD_STRIDE, MAX_SUPPORTED_GS_COLORS, NarrowSolveReadback,
    NarrowSolveStageTimes, STATIC_PRIM_STRIDE, SolverConfig, SolverTimingSource,
};
use crate::oracle::IntegrateStepParams;

const WORKGROUP_SIZE: u32 = 64;
const WIDE_WORKGROUP_SIZE: u32 = 128;
const PASS_INDEX_STRIDE: u64 = 256;
const PASS_INDEX_ENTRIES: u32 = 256;

const COLOR_HEADER_WORDS: u32 = 128;
const COLOR_COUNT_BASE: usize = 0;
const COLOR_OFFSET_BASE: usize = 33;
const COLOR_CURSOR_BASE: usize = 66;
const COLOR_UNCOLORED_IDX: usize = 100;
const COLOR_NUM_COLORS_IDX: usize = 101;
const COLOR_JACOBI_COUNT_IDX: usize = 102;
const COLOR_TOTAL_MANIFOLDS_IDX: usize = 103;

const MAX_GRID_GROUPS: u32 = 4096;
const MAX_COLOR_GROUPS: u32 = 2048;
const MAX_WIDE_COLOR_GROUPS: u32 = 1024;
const MAX_SOLVE_GROUPS: u32 = 1024;
const MAX_JACOBI_GROUPS: u32 = 512;

/// Maximum substeps timed inside one `GpuTimer` query set (64 slots = 6 substeps * 10 + 2 sleep).
const MAX_SINGLE_ENCODER_TIMED_SUBSTEPS: u32 = 6;

static NEXT_STATIC_PRIM_BUFFER_ID: AtomicU64 = AtomicU64::new(1);

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct NarrowSolveUniform {
    body_count: u32,
    max_manifolds: u32,
    max_impulses: u32,
    max_gs_colors: u32,
    h: f32,
    inv_h: f32,
    compliance: f32,
    friction: f32,
    post_integrate: u32,
    _reserved0: u32,
    frame_lo: u32,
    frame_hi: u32,
    max_dyn_pairs: u32,
    max_static_pairs: u32,
    static_node_count: u32,
    _pad0: u32,
}

const _: () = assert!(core::mem::size_of::<NarrowSolveUniform>() == 64);

/// The Rust side of each struct the narrowphase, coloring and solve shaders bind.
#[cfg(test)]
pub(crate) fn contract_rows() -> Vec<regia_render::ContractRow> {
    use core::mem::{offset_of, size_of};
    use regia_render::{ContractRow, contract_row};

    let points = offset_of!(GpuContactManifold, points);
    let point = size_of::<[f32; 4]>();
    vec![
        contract_row!(
            "",
            "NarrowSolveUniform",
            NarrowSolveUniform {
                body_count,
                max_manifolds,
                max_impulses,
                max_gs_colors,
                h,
                inv_h,
                compliance,
                friction,
                post_integrate,
                _reserved0,
                frame_lo,
                frame_hi,
                max_dyn_pairs,
                max_static_pairs,
                static_node_count,
                _pad0
            }
        ),
        // The per-pass table is written as `[value, 0, 0, 0]` words.
        ContractRow::new(
            "",
            "PassIndexUniform",
            size_of::<[u32; 4]>(),
            vec![("value", 0), ("_pad0", 4), ("_pad1", 8), ("_pad2", 12)],
        ),
        ContractRow::new(
            "",
            "GpuContactManifold",
            size_of::<GpuContactManifold>(),
            vec![
                ("body_a", offset_of!(GpuContactManifold, body_a)),
                ("body_b", offset_of!(GpuContactManifold, body_b)),
                ("point_count", offset_of!(GpuContactManifold, point_count)),
                ("flags", offset_of!(GpuContactManifold, flags)),
                (
                    "normal_compliance",
                    offset_of!(GpuContactManifold, normal_compliance),
                ),
                ("p0", points),
                ("p1", points + point),
                ("p2", points + 2 * point),
                ("p3", points + 3 * point),
                ("lambdas", offset_of!(GpuContactManifold, lambdas)),
                ("biases", offset_of!(GpuContactManifold, biases)),
            ],
        ),
        contract_row!(
            "emit_impulses.wgsl",
            "GpuImpulseRecord",
            GpuImpulseRecord {
                impulse,
                point,
                cpu_body,
                generation,
                frame_lo,
                frame_hi
            }
        ),
        contract_row!("", "GpuStaticPrim", GpuStaticPrim { p0, p1, p2 }),
    ]
}

/// Parameters for dispatching narrowphase, coloring, and XPBD solve on an existing broadphase result.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NarrowSolveDispatchParams {
    /// Active GPU body slot count in `0..=bodies.body_capacity()`.
    pub active_bodies: u32,
    /// Substep duration `h` in seconds.
    pub h: f32,
    /// True when `positions` already include `h * v_pred` from `integrate`.
    pub post_integrate: bool,
    /// Clear `dynamics` force and torque buffers at the end of the solve.
    pub clear_forces: bool,
    /// True when at least one active body is a convex hull (`convex_vertex_count > 0`).
    pub has_convex: bool,
    /// Number of active static BVH nodes (`0` when no static world is uploaded).
    pub static_nodes: u32,
    /// Producing simulation frame counter stamped on emitted kinematic impulse records.
    pub frame: u64,
    /// Solver iteration, color-cap, compliance, and friction settings.
    pub config: SolverConfig,
}

/// Borrowed GPU pipelines and buffers passed into [`GpuNarrowSolvePipeline::dispatch_full_frame_timed`].
pub struct FullFrameGpuTargets<'a> {
    /// Compiled broadphase compute pipeline.
    pub bp_pipe: &'a GpuBroadphasePipeline,
    /// Dense SoA GPU body buffers.
    pub bodies: &'a GpuBodyBuffers,
    /// Broadphase scratch and pair output buffers.
    pub bp: &'a mut GpuBroadphaseBuffers,
    /// Static BVH node and triangle buffers.
    pub static_bvh: &'a GpuStaticBvhBuffers,
    /// Per-proxy static narrowphase primitive buffer.
    pub static_prims: &'a GpuStaticPrimBuffers,
    /// Narrowphase, coloring, solver, and impulse buffers.
    pub ns: &'a mut GpuNarrowSolveBuffers,
}

struct NarrowphaseRecordArgs {
    active_bodies: u32,
    max_dyn_pairs: u32,
    max_static_pairs: u32,
    has_convex: bool,
    has_static: bool,
    reset_impulses: bool,
}

struct SolveIterArgs {
    active_bodies: u32,
    solve_groups: u32,
    jacobi_body_groups: u32,
    jacobi_mf_groups: u32,
    max_gs_colors: u32,
    par_colors: u32,
    reverse: bool,
    vel_flags: u32,
}

struct SolveRecordArgs {
    active_bodies: u32,
    max_manifolds: u32,
    iterations: u32,
    max_gs_colors: u32,
    post_integrate: bool,
    clear_forces: bool,
}

/// Parameters for one complete tier-1 GPU physics frame (`substeps` × [integrate, broadphase,
/// narrowphase, color, solve] followed by one sleep pass).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FullFrameDispatchParams {
    /// Active GPU body slot count.
    pub active_bodies: u32,
    /// Full frame duration `dt` in seconds (`h = dt / substeps`).
    pub dt: f32,
    /// Number of substeps per frame (`2` discrete, `1` mobile).
    pub substeps: u32,
    /// Integrate step parameters (`h` should equal `dt / substeps`).
    pub integrate: IntegrateStepParams,
    /// Sleep rest duration threshold in seconds.
    pub time_to_sleep: f32,
    /// Whether world-level sleeping is enabled.
    pub world_enable_sleep: bool,
    /// Scene domain `(min, max)` used for 30-bit Morton quantization.
    pub scene_bounds: ([f32; 3], [f32; 3]),
    /// True when at least one active body is a convex hull.
    pub has_convex: bool,
    /// Producing simulation frame counter.
    pub frame: u64,
    /// Broadphase configuration.
    pub broadphase: BroadphaseConfig,
    /// Narrowphase and XPBD solver configuration.
    pub solver: SolverConfig,
}

/// GPU buffer holding per-proxy world-space static narrowphase primitives.
pub struct GpuStaticPrimBuffers {
    buffer_id: u64,
    prim_capacity: u32,
    active_prims: u32,
    prims: wgpu::Buffer,
}

impl GpuStaticPrimBuffers {
    /// Monotonic identifier unique to the underlying allocation.
    #[must_use]
    pub const fn buffer_id(&self) -> u64 {
        self.buffer_id
    }

    /// Number of uploaded static primitives.
    #[must_use]
    pub const fn active_prims(&self) -> u32 {
        self.active_prims
    }

    /// Underlying `GpuStaticPrim` storage buffer (48-byte stride).
    #[must_use]
    pub const fn prims(&self) -> &wgpu::Buffer {
        &self.prims
    }
}

/// GPU scratch and output buffers for narrowphase, coloring, XPBD solve, and kinematic impulses.
pub struct GpuNarrowSolveBuffers {
    body_capacity: u32,
    max_manifolds_capacity: u32,
    max_impulses_capacity: u32,
    max_static_pairs_capacity: u32,
    bound_body_id: u64,
    bound_bp_id: u64,
    bound_static_prim_id: u64,
    params: wgpu::Buffer,
    narrow_meta: wgpu::Buffer,
    static_convex_pairs: wgpu::Buffer,
    manifolds: wgpu::Buffer,
    prev_linear_vel: wgpu::Buffer,
    prev_angular_vel: wgpu::Buffer,
    color_edges_a: wgpu::Buffer,
    color_edges_b: wgpu::Buffer,
    body_max_prio: wgpu::Buffer,
    color_buf: wgpu::Buffer,
    jacobi_accum: wgpu::Buffer,
    slot_body_keys: wgpu::Buffer,
    impulse_records: wgpu::Buffer,
    impulse_meta: wgpu::Buffer,
    prepare_bind: wgpu::BindGroup,
    narrow_dyn_bind: wgpu::BindGroup,
    narrow_convex_bind: wgpu::BindGroup,
    narrow_static_bind: wgpu::BindGroup,
    filter_static_convex_bind: wgpu::BindGroup,
    narrow_static_convex_bind: wgpu::BindGroup,
    snapshot_vel_bind: wgpu::BindGroup,
    init_manifolds_bind: wgpu::BindGroup,
    color_ctrl_bind: wgpu::BindGroup,
    color_work_bind: wgpu::BindGroup,
    solve_color_bind: wgpu::BindGroup,
    solve_jacobi_bind: wgpu::BindGroup,
    solve_jacobi_apply_bind: wgpu::BindGroup,
    post_solve_bind: wgpu::BindGroup,
    emit_impulses_bind: wgpu::BindGroup,
}

impl GpuNarrowSolveBuffers {
    /// Allocated body slot capacity.
    #[must_use]
    pub const fn body_capacity(&self) -> u32 {
        self.body_capacity
    }

    /// Allocated contact manifold capacity.
    #[must_use]
    pub const fn max_manifolds_capacity(&self) -> u32 {
        self.max_manifolds_capacity
    }

    /// Allocated kinematic impulse record capacity.
    #[must_use]
    pub const fn max_impulses_capacity(&self) -> u32 {
        self.max_impulses_capacity
    }

    /// Contact manifold storage buffer (128-byte stride).
    #[must_use]
    pub const fn manifolds(&self) -> &wgpu::Buffer {
        &self.manifolds
    }

    /// Kinematic impulse record buffer (48-byte stride, spec 146 § 5).
    #[must_use]
    pub const fn impulse_records(&self) -> &wgpu::Buffer {
        &self.impulse_records
    }

    /// 16-byte atomic impulse metadata `[count, overflow_flag, 0, 0]`.
    #[must_use]
    pub const fn impulse_meta(&self) -> &wgpu::Buffer {
        &self.impulse_meta
    }

    /// Dense per-slot `(body_id, generation)` lookup buffer (8-byte stride).
    #[must_use]
    pub const fn slot_body_keys(&self) -> &wgpu::Buffer {
        &self.slot_body_keys
    }
}

/// Compiled wgpu pipelines for narrowphase, contact graph coloring, and XPBD solve.
pub struct GpuNarrowSolvePipeline {
    prepare_layout: wgpu::BindGroupLayout,
    narrow_dyn_layout: wgpu::BindGroupLayout,
    narrow_convex_layout: wgpu::BindGroupLayout,
    narrow_static_layout: wgpu::BindGroupLayout,
    filter_static_convex_layout: wgpu::BindGroupLayout,
    narrow_static_convex_layout: wgpu::BindGroupLayout,
    snapshot_vel_layout: wgpu::BindGroupLayout,
    init_manifolds_layout: wgpu::BindGroupLayout,
    color_ctrl_layout: wgpu::BindGroupLayout,
    color_work_layout: wgpu::BindGroupLayout,
    solve_color_layout: wgpu::BindGroupLayout,
    solve_jacobi_layout: wgpu::BindGroupLayout,
    solve_jacobi_apply_layout: wgpu::BindGroupLayout,
    post_solve_layout: wgpu::BindGroupLayout,
    emit_impulses_layout: wgpu::BindGroupLayout,
    pass_idx_bind: wgpu::BindGroup,
    narrow_prepare_pipe: wgpu::ComputePipeline,
    finalize_narrow_meta_pipe: wgpu::ComputePipeline,
    narrow_dyn_pipe: wgpu::ComputePipeline,
    narrow_convex_pipe: wgpu::ComputePipeline,
    narrow_static_pipe: wgpu::ComputePipeline,
    filter_static_convex_pipe: wgpu::ComputePipeline,
    narrow_static_convex_pipe: wgpu::ComputePipeline,
    snapshot_vel_pipe: wgpu::ComputePipeline,
    init_manifolds_pipe: wgpu::ComputePipeline,
    color_init_pipe: wgpu::ComputePipeline,
    color_clear_prio_pipe: wgpu::ComputePipeline,
    color_propose_pipe: wgpu::ComputePipeline,
    color_assign_pipe: wgpu::ComputePipeline,
    color_tail_pipe: wgpu::ComputePipeline,
    color_copy_jacobi_pipe: wgpu::ComputePipeline,
    solve_color_pipe: wgpu::ComputePipeline,
    solve_color_tail_pipe: wgpu::ComputePipeline,
    jacobi_solve_pipe: wgpu::ComputePipeline,
    jacobi_clear_pipe: wgpu::ComputePipeline,
    jacobi_apply_pipe: wgpu::ComputePipeline,
    post_solve_pipe: wgpu::ComputePipeline,
    emit_impulses_pipe: wgpu::ComputePipeline,
    timer: Option<GpuTimer>,
    timing: SolverTimingSource,
}

impl GpuNarrowSolvePipeline {
    /// Compile all narrowphase, coloring, and XPBD compute pipelines on `device`.
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::ComputeUnavailable`] if compilation or validation fails.
    pub fn new(device: &GpuPhysicsDevice) -> Result<Self, GpuPhysicsError> {
        let wgpu_dev = &device.render_device().device;
        let scope = wgpu_dev.push_error_scope(wgpu::ErrorFilter::Validation);

        let load_mod = |label: &str, src: &str| -> wgpu::ShaderModule {
            wgpu_dev.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some(label),
                source: wgpu::ShaderSource::Wgsl(src.into()),
            })
        };

        let prepare_mod = load_mod("phys_gpu narrow_prepare", include_str!("narrow_prepare.wgsl"));
        let narrow_dyn_mod = load_mod("phys_gpu narrow_dyn", include_str!("narrow_dyn.wgsl"));
        let narrow_convex_mod = load_mod("phys_gpu narrow_convex", include_str!("narrow_convex.wgsl"));
        let narrow_static_mod = load_mod("phys_gpu narrow_static", include_str!("narrow_static.wgsl"));
        let filter_static_convex_mod = load_mod(
            "phys_gpu filter_static_convex",
            include_str!("narrow_filter_static_convex.wgsl"),
        );
        let narrow_static_convex_mod = load_mod(
            "phys_gpu narrow_static_convex",
            include_str!("narrow_static_convex.wgsl"),
        );
        let snapshot_vel_mod = load_mod("phys_gpu snapshot_vel", include_str!("snapshot_vel.wgsl"));
        let init_manifolds_mod = load_mod("phys_gpu init_manifolds", include_str!("init_manifolds.wgsl"));
        let color_ctrl_mod = load_mod("phys_gpu color_ctrl", include_str!("color_ctrl.wgsl"));
        let color_work_mod = load_mod("phys_gpu color_work", include_str!("color_work.wgsl"));
        let solve_color_mod = load_mod("phys_gpu solve_color", include_str!("solve_color.wgsl"));
        let solve_jacobi_mod = load_mod("phys_gpu solve_jacobi", include_str!("solve_jacobi.wgsl"));
        let solve_jacobi_apply_mod = load_mod(
            "phys_gpu solve_jacobi_apply",
            include_str!("solve_jacobi_apply.wgsl"),
        );
        let post_solve_mod = load_mod("phys_gpu post_solve", include_str!("post_solve.wgsl"));
        let emit_impulses_mod = load_mod("phys_gpu emit_impulses", include_str!("emit_impulses.wgsl"));

        let make_bgl = |label: &str, entries: &[wgpu::BindGroupLayoutEntry]| {
            wgpu_dev.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some(label),
                entries,
            })
        };

        // Dynamic-offset uniform table for round/color/flag indices (0..PASS_INDEX_ENTRIES).
        let pass_idx_layout = make_bgl(
            "phys_gpu ns pass_idx bgl",
            &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: true,
                    min_binding_size: wgpu::BufferSize::new(16),
                },
                count: None,
            }],
        );
        let mut pass_idx_bytes = vec![0u8; (PASS_INDEX_STRIDE * u64::from(PASS_INDEX_ENTRIES)) as usize];
        for idx in 0..PASS_INDEX_ENTRIES {
            let at = (u64::from(idx) * PASS_INDEX_STRIDE) as usize;
            let words = [idx, 0u32, 0u32, 0u32];
            pass_idx_bytes[at..at + 16].copy_from_slice(bytemuck::cast_slice(&words));
        }
        let pass_idx_buf = wgpu_dev.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("phys_gpu ns pass_idx table"),
            contents: &pass_idx_bytes,
            usage: wgpu::BufferUsages::UNIFORM,
        });
        device.record_external_buffers(1);
        let pass_idx_bind = wgpu_dev.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("phys_gpu ns pass_idx bg"),
            layout: &pass_idx_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer: &pass_idx_buf,
                    offset: 0,
                    size: wgpu::BufferSize::new(16),
                }),
            }],
        });

        // Every bind group layout stays at <= 8 storage buffers.
        let prepare_layout = make_bgl(
            "phys_gpu ns prepare bgl",
            &[
                uniform_entry(0),
                storage_entry(1, true),
                storage_entry(2, false),
                storage_entry(3, false),
            ],
        );
        let narrow_dyn_layout = make_bgl(
            "phys_gpu ns narrow_dyn bgl",
            &[
                uniform_entry(0),
                storage_entry(1, true),
                storage_entry(2, true),
                storage_entry(3, true),
                storage_entry(4, true),
                storage_entry(5, true),
                storage_entry(6, false),
                storage_entry(7, false),
            ],
        );
        let narrow_convex_layout = make_bgl(
            "phys_gpu ns narrow_convex bgl",
            &[
                uniform_entry(0),
                storage_entry(1, true),
                storage_entry(2, true),
                storage_entry(3, true),
                storage_entry(4, true),
                storage_entry(5, true),
                storage_entry(6, true),
                storage_entry(7, false),
                storage_entry(8, false),
            ],
        );
        let narrow_static_layout = make_bgl(
            "phys_gpu ns narrow_static bgl",
            &[
                uniform_entry(0),
                storage_entry(1, true),
                storage_entry(2, true),
                storage_entry(3, true),
                storage_entry(4, true),
                storage_entry(5, true),
                storage_entry(6, true),
                storage_entry(7, false),
                storage_entry(8, false),
            ],
        );
        let filter_static_convex_layout = make_bgl(
            "phys_gpu ns filter_static_convex bgl",
            &[
                uniform_entry(0),
                storage_entry(1, true),
                storage_entry(2, true),
                storage_entry(3, false),
                storage_entry(4, false),
            ],
        );
        let narrow_static_convex_layout = make_bgl(
            "phys_gpu ns narrow_static_convex bgl",
            &[
                uniform_entry(0),
                storage_entry(1, true),
                storage_entry(2, true),
                storage_entry(3, true),
                storage_entry(4, true),
                storage_entry(5, true),
                storage_entry(6, true),
                storage_entry(7, false),
                storage_entry(8, false),
            ],
        );
        let snapshot_vel_layout = make_bgl(
            "phys_gpu ns snapshot_vel bgl",
            &[
                uniform_entry(0),
                storage_entry(1, true),
                storage_entry(2, true),
                storage_entry(3, false),
                storage_entry(4, false),
            ],
        );
        let init_manifolds_layout = make_bgl(
            "phys_gpu ns init_manifolds bgl",
            &[
                uniform_entry(0),
                storage_entry(1, true),
                storage_entry(2, true),
                storage_entry(3, true),
                storage_entry(4, true),
                storage_entry(5, false),
                storage_entry(6, false),
                storage_entry(7, true),
                storage_entry(8, false),
            ],
        );
        let color_ctrl_layout = make_bgl(
            "phys_gpu ns color_ctrl bgl",
            &[uniform_entry(0), storage_entry(1, false), storage_entry(2, true)],
        );
        let color_work_layout = make_bgl(
            "phys_gpu ns color_work bgl",
            &[
                uniform_entry(0),
                storage_entry(1, false),
                storage_entry(2, false),
                storage_entry(3, false),
                storage_entry(4, false),
            ],
        );
        let solve_color_layout = make_bgl(
            "phys_gpu ns solve_color bgl",
            &[
                uniform_entry(0),
                storage_entry(1, true),
                storage_entry(2, true),
                storage_entry(3, false),
                storage_entry(4, false),
                storage_entry(5, true),
                storage_entry(6, false),
                storage_entry(7, true),
            ],
        );
        let solve_jacobi_layout = make_bgl(
            "phys_gpu ns solve_jacobi bgl",
            &[
                uniform_entry(0),
                storage_entry(1, true),
                storage_entry(2, true),
                storage_entry(3, true),
                storage_entry(4, true),
                storage_entry(5, true),
                storage_entry(6, false),
                storage_entry(7, true),
                storage_entry(8, false),
            ],
        );
        let solve_jacobi_apply_layout = make_bgl(
            "phys_gpu ns solve_jacobi_apply bgl",
            &[
                uniform_entry(0),
                storage_entry(1, false),
                storage_entry(2, false),
                storage_entry(3, false),
                storage_entry(4, true),
            ],
        );
        let post_solve_layout = make_bgl(
            "phys_gpu ns post_solve bgl",
            &[
                uniform_entry(0),
                storage_entry(1, false),
                storage_entry(2, false),
                storage_entry(3, true),
                storage_entry(4, true),
                storage_entry(5, true),
                storage_entry(6, true),
                storage_entry(7, true),
                storage_entry(8, false),
            ],
        );
        let emit_impulses_layout = make_bgl(
            "phys_gpu ns emit_impulses bgl",
            &[
                uniform_entry(0),
                storage_entry(1, true),
                storage_entry(2, true),
                storage_entry(3, false),
                storage_entry(4, false),
                storage_entry(5, true),
            ],
        );

        let make_pipe = |label: &str,
                         bgls: &[&wgpu::BindGroupLayout],
                         module: &wgpu::ShaderModule,
                         entry: &str|
         -> wgpu::ComputePipeline {
            let refs: Vec<Option<&wgpu::BindGroupLayout>> = bgls.iter().map(|b| Some(*b)).collect();
            let layout = wgpu_dev.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some(label),
                bind_group_layouts: &refs,
                immediate_size: 0,
            });
            wgpu_dev.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(label),
                layout: Some(&layout),
                module,
                entry_point: Some(entry),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                cache: None,
            })
        };

        let narrow_prepare_pipe = make_pipe(
            "phys_gpu ns narrow_prepare",
            &[&prepare_layout, &pass_idx_layout],
            &prepare_mod,
            "narrow_prepare",
        );
        let finalize_narrow_meta_pipe = make_pipe(
            "phys_gpu ns finalize_narrow_meta",
            &[&prepare_layout],
            &prepare_mod,
            "finalize_narrow_meta",
        );
        let narrow_dyn_pipe = make_pipe(
            "phys_gpu ns narrow_dyn",
            &[&narrow_dyn_layout],
            &narrow_dyn_mod,
            "narrow_dyn",
        );
        let narrow_convex_pipe = make_pipe(
            "phys_gpu ns narrow_convex",
            &[&narrow_convex_layout],
            &narrow_convex_mod,
            "narrow_convex",
        );
        let narrow_static_pipe = make_pipe(
            "phys_gpu ns narrow_static",
            &[&narrow_static_layout],
            &narrow_static_mod,
            "narrow_static",
        );
        let filter_static_convex_pipe = make_pipe(
            "phys_gpu ns filter_static_convex",
            &[&filter_static_convex_layout],
            &filter_static_convex_mod,
            "filter_static_convex",
        );
        let narrow_static_convex_pipe = make_pipe(
            "phys_gpu ns narrow_static_convex",
            &[&narrow_static_convex_layout],
            &narrow_static_convex_mod,
            "narrow_static_convex",
        );
        let snapshot_vel_pipe = make_pipe(
            "phys_gpu ns snapshot_vel",
            &[&snapshot_vel_layout],
            &snapshot_vel_mod,
            "snapshot_velocities",
        );
        let init_manifolds_pipe = make_pipe(
            "phys_gpu ns init_manifolds",
            &[&init_manifolds_layout],
            &init_manifolds_mod,
            "init_manifolds",
        );
        let color_init_pipe = make_pipe(
            "phys_gpu ns color_init",
            &[&color_ctrl_layout],
            &color_ctrl_mod,
            "color_init",
        );
        let color_clear_prio_pipe = make_pipe(
            "phys_gpu ns color_clear_prio",
            &[&color_work_layout],
            &color_work_mod,
            "color_clear_prio",
        );
        let color_propose_pipe = make_pipe(
            "phys_gpu ns color_propose",
            &[&color_work_layout, &pass_idx_layout],
            &color_work_mod,
            "color_propose",
        );
        let color_assign_pipe = make_pipe(
            "phys_gpu ns color_assign",
            &[&color_work_layout, &pass_idx_layout],
            &color_work_mod,
            "color_assign",
        );
        let color_tail_pipe = make_pipe(
            "phys_gpu ns color_tail",
            &[&color_work_layout, &pass_idx_layout],
            &color_work_mod,
            "color_tail",
        );
        let color_copy_jacobi_pipe = make_pipe(
            "phys_gpu ns color_copy_jacobi",
            &[&color_work_layout],
            &color_work_mod,
            "color_copy_jacobi",
        );
        let solve_color_pipe = make_pipe(
            "phys_gpu ns solve_color",
            &[&solve_color_layout, &pass_idx_layout],
            &solve_color_mod,
            "solve_color",
        );
        let solve_color_tail_pipe = make_pipe(
            "phys_gpu ns solve_color_tail",
            &[&solve_color_layout, &pass_idx_layout],
            &solve_color_mod,
            "solve_color_tail",
        );
        let jacobi_solve_pipe = make_pipe(
            "phys_gpu ns jacobi_solve",
            &[&solve_jacobi_layout, &pass_idx_layout],
            &solve_jacobi_mod,
            "jacobi_solve",
        );
        let jacobi_clear_pipe = make_pipe(
            "phys_gpu ns jacobi_clear",
            &[&solve_jacobi_apply_layout],
            &solve_jacobi_apply_mod,
            "jacobi_clear",
        );
        let jacobi_apply_pipe = make_pipe(
            "phys_gpu ns jacobi_apply",
            &[&solve_jacobi_apply_layout],
            &solve_jacobi_apply_mod,
            "jacobi_apply",
        );
        let post_solve_pipe = make_pipe(
            "phys_gpu ns post_solve",
            &[&post_solve_layout, &pass_idx_layout],
            &post_solve_mod,
            "post_solve_pose_and_clear",
        );
        let emit_impulses_pipe = make_pipe(
            "phys_gpu ns emit_impulses",
            &[&emit_impulses_layout],
            &emit_impulses_mod,
            "emit_kinematic_impulses",
        );

        GpuPhysicsDevice::validate_scope(scope)?;

        let timer = if wgpu_dev.features().contains(wgpu::Features::TIMESTAMP_QUERY) {
            let t = GpuTimer::new(wgpu_dev, 64);
            if t.is_some() {
                device.record_external_buffers(2);
            }
            t
        } else {
            None
        };
        let timing = if timer.is_some() {
            SolverTimingSource::GpuTimestamp
        } else {
            SolverTimingSource::CpuElapsed
        };

        Ok(Self {
            prepare_layout,
            narrow_dyn_layout,
            narrow_convex_layout,
            narrow_static_layout,
            filter_static_convex_layout,
            narrow_static_convex_layout,
            snapshot_vel_layout,
            init_manifolds_layout,
            color_ctrl_layout,
            color_work_layout,
            solve_color_layout,
            solve_jacobi_layout,
            solve_jacobi_apply_layout,
            post_solve_layout,
            emit_impulses_layout,
            pass_idx_bind,
            narrow_prepare_pipe,
            finalize_narrow_meta_pipe,
            narrow_dyn_pipe,
            narrow_convex_pipe,
            narrow_static_pipe,
            filter_static_convex_pipe,
            narrow_static_convex_pipe,
            snapshot_vel_pipe,
            init_manifolds_pipe,
            color_init_pipe,
            color_clear_prio_pipe,
            color_propose_pipe,
            color_assign_pipe,
            color_tail_pipe,
            color_copy_jacobi_pipe,
            solve_color_pipe,
            solve_color_tail_pipe,
            jacobi_solve_pipe,
            jacobi_clear_pipe,
            jacobi_apply_pipe,
            post_solve_pipe,
            emit_impulses_pipe,
            timer,
            timing,
        })
    }

    /// Timing source available for narrowphase and solver passes.
    #[must_use]
    pub const fn timing_source(&self) -> SolverTimingSource {
        self.timing
    }

    /// Allocate an empty static primitive buffer (at least 1 struct for wgpu validation).
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::BodyCap`] on OOM or validation failure.
    pub fn allocate_empty_static_prims(
        &self,
        device: &GpuPhysicsDevice,
    ) -> Result<GpuStaticPrimBuffers, GpuPhysicsError> {
        self.allocate_static_prim_capacity(device, 0)
    }

    /// Upload world-space static narrowphase primitives (growing the GPU buffer when needed).
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::BodyCap`] if the primitive buffer exceeds device limits.
    pub fn upload_static_prims(
        &self,
        device: &GpuPhysicsDevice,
        prims: &[GpuStaticPrim],
        gpu: &mut GpuStaticPrimBuffers,
    ) -> Result<(), GpuPhysicsError> {
        let count = u32::try_from(prims.len()).map_err(|_| GpuPhysicsError::BodyCap)?;
        let bytes_needed = u64::from(count.max(1)) * (STATIC_PRIM_STRIDE as u64);
        if bytes_needed > device.storage_buffer_budget() {
            return Err(GpuPhysicsError::BodyCap);
        }
        if count > gpu.prim_capacity {
            *gpu = self.allocate_static_prim_capacity(device, count.max(gpu.prim_capacity))?;
        }
        if !prims.is_empty() {
            device
                .render_device()
                .queue
                .write_buffer(&gpu.prims, 0, bytemuck::cast_slice(prims));
        }
        gpu.active_prims = count;
        Ok(())
    }

    fn allocate_static_prim_capacity(
        &self,
        device: &GpuPhysicsDevice,
        cap: u32,
    ) -> Result<GpuStaticPrimBuffers, GpuPhysicsError> {
        let wgpu_dev = &device.render_device().device;
        let oom_scope = wgpu_dev.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
        let val_scope = wgpu_dev.push_error_scope(wgpu::ErrorFilter::Validation);
        let prims = device.alloc_buffer(
            "phys_gpu static_prims",
            u64::from(cap.max(1)) * (STATIC_PRIM_STRIDE as u64),
            wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::COPY_SRC,
        );
        let val_err = regia_core::tasks::block_on(val_scope.pop());
        let oom_err = regia_core::tasks::block_on(oom_scope.pop());
        if oom_err.is_some() || val_err.is_some() {
            return Err(GpuPhysicsError::BodyCap);
        }
        Ok(GpuStaticPrimBuffers {
            buffer_id: NEXT_STATIC_PRIM_BUFFER_ID.fetch_add(1, Ordering::Relaxed),
            prim_capacity: cap,
            active_prims: 0,
            prims,
        })
    }

    /// Allocate GPU buffers for narrowphase, coloring, XPBD solve, and kinematic impulse records.
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::BodyCap`] if any buffer exceeds the device storage budget.
    pub fn allocate_buffers(
        &self,
        device: &GpuPhysicsDevice,
        bodies: &GpuBodyBuffers,
        bp: &GpuBroadphaseBuffers,
        static_prims: &GpuStaticPrimBuffers,
        max_manifolds: u32,
        max_impulses: u32,
    ) -> Result<GpuNarrowSolveBuffers, GpuPhysicsError> {
        let cap = bodies.body_capacity();
        let slots = cap.max(1);
        let mf_cap = max_manifolds.max(64);
        let imp_cap = max_impulses.max(64);
        let static_pair_cap = bp.max_static_pairs_capacity().max(64);

        let budget = device.storage_buffer_budget();
        let manifold_bytes = u64::from(mf_cap) * (CONTACT_MANIFOLD_STRIDE as u64);
        let edge_bytes = u64::from(mf_cap) * 16;
        let color_bytes = u64::from(COLOR_HEADER_WORDS.saturating_add(mf_cap)) * 4;
        let vel_bytes = u64::from(slots) * 16;
        let prio_bytes = u64::from(slots) * 4;
        let jacobi_bytes = u64::from(slots) * 32;
        let key_bytes = u64::from(slots) * 8;
        let impulse_bytes = u64::from(imp_cap) * (IMPULSE_RECORD_STRIDE as u64);
        let static_cvx_bytes = u64::from(static_pair_cap) * 8;

        for size in [
            manifold_bytes,
            edge_bytes,
            color_bytes,
            vel_bytes,
            prio_bytes,
            jacobi_bytes,
            key_bytes,
            impulse_bytes,
            static_cvx_bytes,
        ] {
            if size > budget {
                return Err(GpuPhysicsError::BodyCap);
            }
        }

        let wgpu_dev = &device.render_device().device;
        let oom_scope = wgpu_dev.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
        let val_scope = wgpu_dev.push_error_scope(wgpu::ErrorFilter::Validation);

        let rw = wgpu::BufferUsages::STORAGE;
        let rw_copy =
            wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC | wgpu::BufferUsages::COPY_DST;
        let params = device.alloc_buffer(
            "phys_gpu ns params",
            core::mem::size_of::<NarrowSolveUniform>() as u64,
            wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        );
        let narrow_meta = device.alloc_buffer("phys_gpu ns narrow_meta", 64, rw_copy);
        let static_convex_pairs =
            device.alloc_buffer("phys_gpu ns static_convex_pairs", static_cvx_bytes.max(64), rw);
        let manifolds = device.alloc_buffer("phys_gpu ns manifolds", manifold_bytes.max(128), rw_copy);
        let prev_linear_vel = device.alloc_buffer("phys_gpu ns prev_lin_vel", vel_bytes.max(16), rw);
        let prev_angular_vel = device.alloc_buffer("phys_gpu ns prev_ang_vel", vel_bytes.max(16), rw);
        let color_edges_a = device.alloc_buffer("phys_gpu ns color_edges_a", edge_bytes.max(64), rw);
        let color_edges_b = device.alloc_buffer("phys_gpu ns color_edges_b", edge_bytes.max(64), rw);
        let body_max_prio = device.alloc_buffer("phys_gpu ns body_max_prio", prio_bytes.max(16), rw);
        let color_buf = device.alloc_buffer("phys_gpu ns color_buf", color_bytes.max(512), rw_copy);
        let jacobi_accum = device.alloc_buffer("phys_gpu ns jacobi_accum", jacobi_bytes.max(32), rw);
        let slot_body_keys = device.alloc_buffer("phys_gpu ns slot_body_keys", key_bytes.max(16), rw_copy);
        let impulse_records =
            device.alloc_buffer("phys_gpu ns impulse_records", impulse_bytes.max(48), rw_copy);
        let impulse_meta = device.alloc_buffer("phys_gpu ns impulse_meta", 16, rw_copy);

        let src = NsBindSources {
            params: &params,
            bodies,
            bp,
            static_prims,
            narrow_meta: &narrow_meta,
            static_convex_pairs: &static_convex_pairs,
            manifolds: &manifolds,
            prev_linear_vel: &prev_linear_vel,
            prev_angular_vel: &prev_angular_vel,
            color_edges_a: &color_edges_a,
            color_edges_b: &color_edges_b,
            body_max_prio: &body_max_prio,
            color_buf: &color_buf,
            jacobi_accum: &jacobi_accum,
            slot_body_keys: &slot_body_keys,
            impulse_records: &impulse_records,
            impulse_meta: &impulse_meta,
        };
        let bgs = self.build_bind_groups(wgpu_dev, &src);

        let val_err = regia_core::tasks::block_on(val_scope.pop());
        let oom_err = regia_core::tasks::block_on(oom_scope.pop());
        if oom_err.is_some() || val_err.is_some() {
            return Err(GpuPhysicsError::BodyCap);
        }

        Ok(GpuNarrowSolveBuffers {
            body_capacity: cap,
            max_manifolds_capacity: mf_cap,
            max_impulses_capacity: imp_cap,
            max_static_pairs_capacity: static_pair_cap,
            bound_body_id: bodies.buffer_id(),
            bound_bp_id: bp.buffer_id(),
            bound_static_prim_id: static_prims.buffer_id(),
            params,
            narrow_meta,
            static_convex_pairs,
            manifolds,
            prev_linear_vel,
            prev_angular_vel,
            color_edges_a,
            color_edges_b,
            body_max_prio,
            color_buf,
            jacobi_accum,
            slot_body_keys,
            impulse_records,
            impulse_meta,
            prepare_bind: bgs.prepare,
            narrow_dyn_bind: bgs.narrow_dyn,
            narrow_convex_bind: bgs.narrow_convex,
            narrow_static_bind: bgs.narrow_static,
            filter_static_convex_bind: bgs.filter_static_convex,
            narrow_static_convex_bind: bgs.narrow_static_convex,
            snapshot_vel_bind: bgs.snapshot_vel,
            init_manifolds_bind: bgs.init_manifolds,
            color_ctrl_bind: bgs.color_ctrl,
            color_work_bind: bgs.color_work,
            solve_color_bind: bgs.solve_color,
            solve_jacobi_bind: bgs.solve_jacobi,
            solve_jacobi_apply_bind: bgs.solve_jacobi_apply,
            post_solve_bind: bgs.post_solve,
            emit_impulses_bind: bgs.emit_impulses,
        })
    }

    /// Upload per-slot `(BodyId, generation)` keys for kinematic impulse emission.
    pub fn upload_slot_body_keys(
        &self,
        device: &GpuPhysicsDevice,
        host: &SoaHostBuffers,
        ns: &GpuNarrowSolveBuffers,
    ) {
        let count = host.len().min(ns.body_capacity as usize);
        if count == 0 {
            return;
        }
        let mut keys = Vec::with_capacity(count);
        for slot in 0..count {
            if let Some(k) = host.side_table.body_at_slot(slot as u32) {
                keys.push([k.id.index() as u32, k.generation]);
            } else {
                keys.push([slot as u32, 0]);
            }
        }
        device
            .render_device()
            .queue
            .write_buffer(&ns.slot_body_keys, 0, bytemuck::cast_slice(&keys));
    }

    /// Dispatch narrowphase, coloring, and XPBD solve on the most recent broadphase buffers.
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::BadParams`], [`GpuPhysicsError::BodyCap`], or
    /// [`GpuPhysicsError::ComputeUnavailable`].
    pub fn dispatch_narrow_solve_after_broadphase(
        &self,
        device: &GpuPhysicsDevice,
        bodies: &GpuBodyBuffers,
        bp: &GpuBroadphaseBuffers,
        static_prims: &GpuStaticPrimBuffers,
        ns: &mut GpuNarrowSolveBuffers,
        params: NarrowSolveDispatchParams,
    ) -> Result<NarrowSolveStageTimes, GpuPhysicsError> {
        let _span = tracing::trace_span!(
            "phys_gpu.narrow_solve",
            bodies = params.active_bodies,
            iters = params.config.iterations
        )
        .entered();
        params.config.validate()?;
        if !params.h.is_finite() || params.h <= 0.0 {
            return Err(GpuPhysicsError::BadParams);
        }
        if params.active_bodies > ns.body_capacity || params.active_bodies > bodies.body_capacity() {
            return Err(GpuPhysicsError::BodyCap);
        }
        self.ensure_bindings(device, bodies, bp, static_prims, ns);

        let uniform = NarrowSolveUniform {
            body_count: params.active_bodies,
            max_manifolds: ns.max_manifolds_capacity,
            max_impulses: ns.max_impulses_capacity,
            max_gs_colors: params.config.max_gs_colors,
            h: params.h,
            inv_h: 1.0 / params.h,
            compliance: params.config.compliance,
            friction: params.config.friction,
            post_integrate: u32::from(params.post_integrate),
            _reserved0: 0,
            frame_lo: params.frame as u32,
            frame_hi: (params.frame >> 32) as u32,
            max_dyn_pairs: bp.max_pairs_capacity(),
            max_static_pairs: bp.max_static_pairs_capacity().min(ns.max_static_pairs_capacity),
            static_node_count: params.static_nodes,
            _pad0: 0,
        };
        device
            .render_device()
            .queue
            .write_buffer(&ns.params, 0, bytemuck::bytes_of(&uniform));

        let wgpu_dev = &device.render_device().device;
        if let Some(timer) = self.timer.as_ref() {
            let mut encoder = wgpu_dev.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("phys_gpu narrow_solve timed"),
            });
            self.record_narrowphase(
                &mut encoder,
                ns,
                NarrowphaseRecordArgs {
                    active_bodies: params.active_bodies,
                    max_dyn_pairs: uniform.max_dyn_pairs,
                    max_static_pairs: uniform.max_static_pairs,
                    has_convex: params.has_convex,
                    has_static: params.static_nodes > 0,
                    reset_impulses: true,
                },
                Some((timer, 0)),
            );
            self.record_coloring(
                &mut encoder,
                ns,
                params.active_bodies,
                ns.max_manifolds_capacity,
                params.config.max_gs_colors,
                Some((timer, 2)),
            );
            self.record_solve(
                &mut encoder,
                ns,
                SolveRecordArgs {
                    active_bodies: params.active_bodies,
                    max_manifolds: ns.max_manifolds_capacity,
                    iterations: params.config.iterations,
                    max_gs_colors: params.config.max_gs_colors,
                    post_integrate: params.post_integrate,
                    clear_forces: params.clear_forces,
                },
                Some((timer, 4)),
            );
            timer.resolve(&mut encoder, 6);
            device.submit_encoder(encoder)?;
            let ms = timer
                .read_ms(wgpu_dev, &device.render_device().queue)
                .ok_or(GpuPhysicsError::ComputeUnavailable)?;
            if ms.len() < 3 {
                return Err(GpuPhysicsError::ComputeUnavailable);
            }
            Ok(NarrowSolveStageTimes {
                narrowphase_ms: ms[0],
                color_ms: ms[1],
                solve_ms: ms[2],
                source: SolverTimingSource::GpuTimestamp,
            })
        } else {
            let t0 = std::time::Instant::now();
            let mut enc0 = wgpu_dev.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("phys_gpu narrowphase cpu"),
            });
            self.record_narrowphase(
                &mut enc0,
                ns,
                NarrowphaseRecordArgs {
                    active_bodies: params.active_bodies,
                    max_dyn_pairs: uniform.max_dyn_pairs,
                    max_static_pairs: uniform.max_static_pairs,
                    has_convex: params.has_convex,
                    has_static: params.static_nodes > 0,
                    reset_impulses: true,
                },
                None,
            );
            device.submit_encoder(enc0)?;
            let narrowphase_ms = t0.elapsed().as_secs_f32() * 1_000.0;

            let t1 = std::time::Instant::now();
            let mut enc1 = wgpu_dev.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("phys_gpu color cpu"),
            });
            self.record_coloring(
                &mut enc1,
                ns,
                params.active_bodies,
                ns.max_manifolds_capacity,
                params.config.max_gs_colors,
                None,
            );
            device.submit_encoder(enc1)?;
            let color_ms = t1.elapsed().as_secs_f32() * 1_000.0;

            let t2 = std::time::Instant::now();
            let mut enc2 = wgpu_dev.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("phys_gpu solve cpu"),
            });
            self.record_solve(
                &mut enc2,
                ns,
                SolveRecordArgs {
                    active_bodies: params.active_bodies,
                    max_manifolds: ns.max_manifolds_capacity,
                    iterations: params.config.iterations,
                    max_gs_colors: params.config.max_gs_colors,
                    post_integrate: params.post_integrate,
                    clear_forces: params.clear_forces,
                },
                None,
            );
            device.submit_encoder(enc2)?;
            let solve_ms = t2.elapsed().as_secs_f32() * 1_000.0;

            Ok(NarrowSolveStageTimes {
                narrowphase_ms,
                color_ms,
                solve_ms,
                source: SolverTimingSource::CpuElapsed,
            })
        }
    }

    /// Dispatch coloring (optional) and XPBD solve directly on hand-built contact manifolds.
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::BadParams`], [`GpuPhysicsError::BodyCap`], or
    /// [`GpuPhysicsError::ComputeUnavailable`].
    pub fn dispatch_direct_solve(
        &self,
        device: &GpuPhysicsDevice,
        bodies: &GpuBodyBuffers,
        ns: &mut GpuNarrowSolveBuffers,
        active_bodies: u32,
        input: &DirectSolveInput<'_>,
    ) -> Result<NarrowSolveStageTimes, GpuPhysicsError> {
        input.config.validate()?;
        if !input.h.is_finite() || input.h <= 0.0 {
            return Err(GpuPhysicsError::BadParams);
        }
        let m_count = u32::try_from(input.manifolds.len()).map_err(|_| GpuPhysicsError::BodyCap)?;
        if active_bodies > ns.body_capacity
            || active_bodies > bodies.body_capacity()
            || m_count > ns.max_manifolds_capacity
        {
            return Err(GpuPhysicsError::BodyCap);
        }

        let queue = &device.render_device().queue;
        let uniform = NarrowSolveUniform {
            body_count: active_bodies,
            max_manifolds: ns.max_manifolds_capacity,
            max_impulses: ns.max_impulses_capacity,
            max_gs_colors: input.config.max_gs_colors,
            h: input.h,
            inv_h: 1.0 / input.h,
            compliance: input.config.compliance,
            friction: input.config.friction,
            post_integrate: u32::from(input.post_integrate),
            _reserved0: 0,
            frame_lo: input.frame as u32,
            frame_hi: (input.frame >> 32) as u32,
            max_dyn_pairs: 0,
            max_static_pairs: 0,
            static_node_count: 0,
            _pad0: 0,
        };
        queue.write_buffer(&ns.params, 0, bytemuck::bytes_of(&uniform));
        if !input.manifolds.is_empty() {
            queue.write_buffer(&ns.manifolds, 0, bytemuck::cast_slice(input.manifolds));
        }

        // Default slot keys `[slot, 0]` for synthetic direct-solve tests without a core World.
        if active_bodies > 0 {
            let keys: Vec<[u32; 2]> = (0..active_bodies).map(|s| [s, 0]).collect();
            queue.write_buffer(&ns.slot_body_keys, 0, bytemuck::cast_slice(&keys));
        }

        let meta_words: [u32; 9] = [m_count, 0, 0, 0, 0, 0, m_count, 1, 1];
        queue.write_buffer(&ns.narrow_meta, 0, bytemuck::cast_slice(&meta_words));
        let imp_meta = [0u32; 4];
        queue.write_buffer(&ns.impulse_meta, 0, bytemuck::cast_slice(&imp_meta));

        let run_gpu_coloring = if let Some(buckets) = input.explicit_colors {
            if buckets.len() > (input.config.max_gs_colors as usize) {
                return Err(GpuPhysicsError::BadParams);
            }
            let max_c = input.config.max_gs_colors as usize;
            let jacobi_slice = input.explicit_jacobi.unwrap_or(&[]);
            let total_listed: usize = buckets.iter().map(Vec::len).sum::<usize>() + jacobi_slice.len();
            let mut color_words = vec![0u32; (COLOR_HEADER_WORDS as usize) + total_listed.max(1)];
            let mut acc = 0u32;
            let mut used = 0u32;
            for (k, bucket) in buckets.iter().enumerate() {
                let cnt = bucket.len() as u32;
                color_words[COLOR_COUNT_BASE + k] = cnt;
                color_words[COLOR_OFFSET_BASE + k] = acc;
                color_words[COLOR_CURSOR_BASE + k] = acc + cnt;
                for &m_idx in bucket {
                    color_words[(COLOR_HEADER_WORDS as usize) + (acc as usize)] = m_idx;
                    acc += 1;
                }
                if cnt > 0 {
                    used = (k + 1) as u32;
                }
            }
            let j_cnt = jacobi_slice.len() as u32;
            color_words[COLOR_COUNT_BASE + max_c] = j_cnt;
            color_words[COLOR_OFFSET_BASE + max_c] = acc;
            color_words[COLOR_CURSOR_BASE + max_c] = acc + j_cnt;
            for &m_idx in jacobi_slice {
                color_words[(COLOR_HEADER_WORDS as usize) + (acc as usize)] = m_idx;
                acc += 1;
            }
            color_words[COLOR_UNCOLORED_IDX] = j_cnt;
            color_words[COLOR_NUM_COLORS_IDX] = used;
            color_words[COLOR_JACOBI_COUNT_IDX] = j_cnt;
            color_words[COLOR_TOTAL_MANIFOLDS_IDX] = m_count;
            queue.write_buffer(&ns.color_buf, 0, bytemuck::cast_slice(&color_words));
            false
        } else {
            true
        };

        let wgpu_dev = &device.render_device().device;
        let mut encoder = wgpu_dev.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("phys_gpu direct solve"),
        });

        // Snapshot pre-solve velocities and initialize manifold biases.
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("phys_gpu direct init"),
                timestamp_writes: None,
            });
            if active_bodies > 0 {
                pass.set_pipeline(&self.snapshot_vel_pipe);
                pass.set_bind_group(0, &ns.snapshot_vel_bind, &[]);
                pass.dispatch_workgroups(workgroups(active_bodies).min(MAX_GRID_GROUPS), 1, 1);
            }
            if m_count > 0 {
                pass.set_pipeline(&self.init_manifolds_pipe);
                pass.set_bind_group(0, &ns.init_manifolds_bind, &[]);
                pass.dispatch_workgroups(workgroups(m_count).min(MAX_GRID_GROUPS), 1, 1);
            }
        }
        if run_gpu_coloring {
            self.record_coloring(
                &mut encoder,
                ns,
                active_bodies,
                m_count.max(1),
                input.config.max_gs_colors,
                None,
            );
        }
        self.record_solve(
            &mut encoder,
            ns,
            SolveRecordArgs {
                active_bodies,
                max_manifolds: m_count.max(1),
                iterations: input.config.iterations,
                max_gs_colors: input.config.max_gs_colors,
                post_integrate: input.post_integrate,
                clear_forces: input.clear_forces,
            },
            None,
        );
        let t0 = std::time::Instant::now();
        device.submit_encoder(encoder)?;
        let elapsed_ms = t0.elapsed().as_secs_f32() * 1_000.0;
        Ok(NarrowSolveStageTimes {
            narrowphase_ms: 0.0,
            color_ms: 0.0,
            solve_ms: elapsed_ms,
            source: SolverTimingSource::CpuElapsed,
        })
    }

    /// Dispatch one complete tier-1 GPU physics frame (`substeps` × [integrate, broadphase,
    /// narrowphase, contact coloring, XPBD solve] followed by one sleep pass) in one command
    /// encoder with GPU timestamps and zero CPU readback on the timed path.
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::BadParams`], [`GpuPhysicsError::BodyCap`], or
    /// [`GpuPhysicsError::ComputeUnavailable`].
    pub fn dispatch_full_frame_timed(
        &self,
        device: &GpuPhysicsDevice,
        targets: FullFrameGpuTargets<'_>,
        params: FullFrameDispatchParams,
    ) -> Result<FullFrameTimes, GpuPhysicsError> {
        let FullFrameGpuTargets {
            bp_pipe,
            bodies,
            bp,
            static_bvh,
            static_prims,
            ns,
        } = targets;
        let _span = tracing::trace_span!(
            "phys_gpu.full_frame",
            bodies = params.active_bodies,
            substeps = params.substeps,
            iters = params.solver.iterations
        )
        .entered();
        params.solver.validate()?;
        if !params.dt.is_finite() || params.dt <= 0.0 || params.substeps == 0 {
            return Err(GpuPhysicsError::BadParams);
        }
        if params.active_bodies > ns.body_capacity || params.active_bodies > bodies.body_capacity() {
            return Err(GpuPhysicsError::BodyCap);
        }

        let bp_prep = bp_pipe.prepare_for_encoder(
            device,
            bodies,
            static_bvh,
            bp,
            BroadphaseDispatchParams {
                active_bodies: params.active_bodies,
                scene_bounds: params.scene_bounds,
                config: params.broadphase,
            },
        )?;
        self.ensure_bindings(device, bodies, bp, static_prims, ns);

        let h = params.dt / (params.substeps as f32);
        let mut int_params = params.integrate;
        int_params.h = h;
        int_params.inv_dt = 1.0 / params.dt;
        device.write_integrate_uniform(bodies, params.active_bodies, &int_params);
        device.write_sleep_uniform(
            bodies,
            params.active_bodies,
            params.dt,
            params.time_to_sleep,
            params.world_enable_sleep,
        );

        let ns_uniform = NarrowSolveUniform {
            body_count: params.active_bodies,
            max_manifolds: ns.max_manifolds_capacity,
            max_impulses: ns.max_impulses_capacity,
            max_gs_colors: params.solver.max_gs_colors,
            h,
            inv_h: 1.0 / h,
            compliance: params.solver.compliance,
            friction: params.solver.friction,
            post_integrate: 1,
            _reserved0: 0,
            frame_lo: params.frame as u32,
            frame_hi: (params.frame >> 32) as u32,
            max_dyn_pairs: bp.max_pairs_capacity(),
            max_static_pairs: bp.max_static_pairs_capacity().min(ns.max_static_pairs_capacity),
            static_node_count: bp_prep.static_nodes,
            _pad0: 0,
        };
        device
            .render_device()
            .queue
            .write_buffer(&ns.params, 0, bytemuck::bytes_of(&ns_uniform));

        let wgpu_dev = &device.render_device().device;
        if let Some(timer) = self
            .timer
            .as_ref()
            .filter(|_| params.substeps <= MAX_SINGLE_ENCODER_TIMED_SUBSTEPS)
        {
            let mut encoder = wgpu_dev.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("phys_gpu full frame timed"),
            });
            for sub in 0..params.substeps {
                let base = sub * 10;
                device.record_integrate_pass(
                    &mut encoder,
                    bodies,
                    params.active_bodies,
                    ts_both(Some((timer, base))),
                );
                bp_pipe.record_all_stages(&mut encoder, bp, bp_prep, Some((timer, base + 2)));
                self.record_narrowphase(
                    &mut encoder,
                    ns,
                    NarrowphaseRecordArgs {
                        active_bodies: params.active_bodies,
                        max_dyn_pairs: ns_uniform.max_dyn_pairs,
                        max_static_pairs: ns_uniform.max_static_pairs,
                        has_convex: params.has_convex,
                        has_static: bp_prep.static_nodes > 0,
                        reset_impulses: sub == 0,
                    },
                    Some((timer, base + 4)),
                );
                self.record_coloring(
                    &mut encoder,
                    ns,
                    params.active_bodies,
                    ns.max_manifolds_capacity,
                    params.solver.max_gs_colors,
                    Some((timer, base + 6)),
                );
                self.record_solve(
                    &mut encoder,
                    ns,
                    SolveRecordArgs {
                        active_bodies: params.active_bodies,
                        max_manifolds: ns.max_manifolds_capacity,
                        iterations: params.solver.iterations,
                        max_gs_colors: params.solver.max_gs_colors,
                        post_integrate: true,
                        clear_forces: sub + 1 == params.substeps,
                    },
                    Some((timer, base + 8)),
                );
            }
            let sleep_slot = params.substeps * 10;
            device.record_sleep_pass(
                &mut encoder,
                bodies,
                params.active_bodies,
                ts_both(Some((timer, sleep_slot))),
            );
            let total_queries = sleep_slot + 2;
            timer.resolve(&mut encoder, total_queries);
            device.submit_encoder(encoder)?;

            let ms = timer
                .read_ms(wgpu_dev, &device.render_device().queue)
                .ok_or(GpuPhysicsError::ComputeUnavailable)?;
            let expected_pairs = (total_queries / 2) as usize;
            if ms.len() < expected_pairs {
                return Err(GpuPhysicsError::ComputeUnavailable);
            }
            let mut out = FullFrameTimes::zero(SolverTimingSource::GpuTimestamp);
            for sub in 0..(params.substeps as usize) {
                let base = sub * 5;
                out.integrate_ms += ms[base];
                out.broadphase_ms += ms[base + 1];
                out.narrowphase_ms += ms[base + 2];
                out.color_ms += ms[base + 3];
                out.solve_ms += ms[base + 4];
            }
            out.sleep_ms = ms[(params.substeps as usize) * 5];
            Ok(out)
        } else {
            let mut out = FullFrameTimes::zero(SolverTimingSource::CpuElapsed);
            for sub in 0..params.substeps {
                let t0 = std::time::Instant::now();
                let mut e0 = wgpu_dev.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("phys_gpu full_frame integrate"),
                });
                device.record_integrate_pass(&mut e0, bodies, params.active_bodies, None);
                device.submit_encoder(e0)?;
                out.integrate_ms += t0.elapsed().as_secs_f32() * 1_000.0;

                let t1 = std::time::Instant::now();
                let mut e1 = wgpu_dev.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("phys_gpu full_frame broadphase"),
                });
                bp_pipe.record_all_stages(&mut e1, bp, bp_prep, None);
                device.submit_encoder(e1)?;
                out.broadphase_ms += t1.elapsed().as_secs_f32() * 1_000.0;

                let t2 = std::time::Instant::now();
                let mut e2 = wgpu_dev.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("phys_gpu full_frame narrowphase"),
                });
                self.record_narrowphase(
                    &mut e2,
                    ns,
                    NarrowphaseRecordArgs {
                        active_bodies: params.active_bodies,
                        max_dyn_pairs: ns_uniform.max_dyn_pairs,
                        max_static_pairs: ns_uniform.max_static_pairs,
                        has_convex: params.has_convex,
                        has_static: bp_prep.static_nodes > 0,
                        reset_impulses: sub == 0,
                    },
                    None,
                );
                device.submit_encoder(e2)?;
                out.narrowphase_ms += t2.elapsed().as_secs_f32() * 1_000.0;

                let t3 = std::time::Instant::now();
                let mut e3 = wgpu_dev.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("phys_gpu full_frame color"),
                });
                self.record_coloring(
                    &mut e3,
                    ns,
                    params.active_bodies,
                    ns.max_manifolds_capacity,
                    params.solver.max_gs_colors,
                    None,
                );
                device.submit_encoder(e3)?;
                out.color_ms += t3.elapsed().as_secs_f32() * 1_000.0;

                let t4 = std::time::Instant::now();
                let mut e4 = wgpu_dev.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("phys_gpu full_frame solve"),
                });
                self.record_solve(
                    &mut e4,
                    ns,
                    SolveRecordArgs {
                        active_bodies: params.active_bodies,
                        max_manifolds: ns.max_manifolds_capacity,
                        iterations: params.solver.iterations,
                        max_gs_colors: params.solver.max_gs_colors,
                        post_integrate: true,
                        clear_forces: sub + 1 == params.substeps,
                    },
                    None,
                );
                device.submit_encoder(e4)?;
                out.solve_ms += t4.elapsed().as_secs_f32() * 1_000.0;
            }
            let t5 = std::time::Instant::now();
            let mut e5 = wgpu_dev.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("phys_gpu full_frame sleep"),
            });
            device.record_sleep_pass(&mut e5, bodies, params.active_bodies, None);
            device.submit_encoder(e5)?;
            out.sleep_ms = t5.elapsed().as_secs_f32() * 1_000.0;
            Ok(out)
        }
    }

    /// Read back manifolds, coloring buckets, kinematic impulses, and dynamics forces for tests.
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::ComputeUnavailable`] if staging copy or mapping fails.
    pub fn readback(
        &self,
        device: &GpuPhysicsDevice,
        bodies: &GpuBodyBuffers,
        ns: &GpuNarrowSolveBuffers,
        active_bodies: u32,
        max_gs_colors: u32,
    ) -> Result<NarrowSolveReadback, GpuPhysicsError> {
        let meta_bytes = device.readback_bytes(&ns.narrow_meta, 32)?;
        let meta = bytes_to_u32_vec(&meta_bytes)?;
        if meta.len() < 8 {
            return Err(GpuPhysicsError::ComputeUnavailable);
        }
        let raw_manifold_count = meta[0];
        let bp_flags = BroadphaseFlags(meta[3]);
        let manifold_overflow = meta[4] != 0;
        let active_manifolds = meta[6].min(ns.max_manifolds_capacity);

        let mut manifolds: Vec<GpuContactManifold> = if active_manifolds == 0 {
            Vec::new()
        } else {
            let bytes = device.readback_bytes(
                &ns.manifolds,
                u64::from(active_manifolds) * (CONTACT_MANIFOLD_STRIDE as u64),
            )?;
            cast_pod_vec(&bytes)?
        };

        let color_words_len = (COLOR_HEADER_WORDS as usize) + (active_manifolds as usize);
        let color_bytes = device.readback_bytes(&ns.color_buf, (color_words_len as u64) * 4)?;
        let color_words = bytes_to_u32_vec(&color_bytes)?;
        let clamped_max_c = max_gs_colors.min(MAX_SUPPORTED_GS_COLORS) as usize;
        let color_counts = color_words[COLOR_COUNT_BASE..=COLOR_COUNT_BASE + clamped_max_c].to_vec();
        let colors_used = color_words[COLOR_NUM_COLORS_IDX];
        let jacobi_contact_count = color_words[COLOR_JACOBI_COUNT_IDX];
        let colored_indices = if active_manifolds == 0 {
            Vec::new()
        } else {
            color_words
                [(COLOR_HEADER_WORDS as usize)..(COLOR_HEADER_WORDS as usize) + (active_manifolds as usize)]
                .to_vec()
        };
        // Populate manifold color bits on readback from the compacted color buckets so
        // `GpuContactManifold::assigned_color()` stays exact without GPU manifold writes during coloring.
        let mut bucket_cursor = 0usize;
        for (color, &cnt) in color_counts.iter().take(clamped_max_c).enumerate() {
            let end = (bucket_cursor + (cnt as usize)).min(colored_indices.len());
            for &m_idx in &colored_indices[bucket_cursor..end] {
                if let Some(mf) = manifolds.get_mut(m_idx as usize) {
                    mf.flags = (mf.flags & 0xffff_00ff) | (((color as u32) & 0xff) << 8);
                }
            }
            bucket_cursor = end;
        }

        let imp_meta_bytes = device.readback_bytes(&ns.impulse_meta, 16)?;
        let imp_meta = bytes_to_u32_vec(&imp_meta_bytes)?;
        let raw_impulses = imp_meta.first().copied().unwrap_or(0);
        let impulse_overflow = imp_meta.get(1).copied().unwrap_or(0) != 0;
        let active_impulses = raw_impulses.min(ns.max_impulses_capacity);
        let impulses: Vec<GpuImpulseRecord> = if active_impulses == 0 {
            Vec::new()
        } else {
            let bytes = device.readback_bytes(
                &ns.impulse_records,
                u64::from(active_impulses) * (IMPULSE_RECORD_STRIDE as u64),
            )?;
            cast_pod_vec(&bytes)?
        };

        let (dynamics_forces, dynamics_torques) = if active_bodies == 0 {
            (Vec::new(), Vec::new())
        } else {
            let dyn_bytes = device.readback_bytes(
                bodies.dynamics(),
                u64::from(active_bodies) * (DYNAMICS_STRIDE as u64),
            )?;
            let dyns: Vec<GpuDynamics> = cast_pod_vec(&dyn_bytes)?;
            let forces = dyns
                .iter()
                .map(|d| {
                    [
                        d.force_gravity_scale[0],
                        d.force_gravity_scale[1],
                        d.force_gravity_scale[2],
                    ]
                })
                .collect();
            let torques = dyns
                .iter()
                .map(|d| {
                    [
                        d.torque_linear_damping[0],
                        d.torque_linear_damping[1],
                        d.torque_linear_damping[2],
                    ]
                })
                .collect();
            (forces, torques)
        };

        Ok(NarrowSolveReadback {
            broadphase_flags: bp_flags,
            raw_manifold_count,
            manifolds,
            colors_used,
            jacobi_contact_count,
            color_counts,
            colored_indices,
            impulses,
            manifold_overflow,
            impulse_overflow,
            dynamics_forces,
            dynamics_torques,
        })
    }

    fn record_narrowphase(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        ns: &GpuNarrowSolveBuffers,
        args: NarrowphaseRecordArgs,
        stamp: Option<(&GpuTimer, u32)>,
    ) {
        let NarrowphaseRecordArgs {
            active_bodies,
            max_dyn_pairs,
            max_static_pairs,
            has_convex,
            has_static,
            reset_impulses,
        } = args;
        let dyn_groups = workgroups(max_dyn_pairs).min(MAX_GRID_GROUPS);
        let static_groups = workgroups(max_static_pairs).min(MAX_COLOR_GROUPS);
        let body_groups = workgroups(active_bodies).min(MAX_GRID_GROUPS);
        let mf_groups = workgroups(ns.max_manifolds_capacity).min(MAX_GRID_GROUPS);

        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("phys_gpu narrowphase"),
            timestamp_writes: ts_both(stamp),
        });
        let reset_off = (u64::from(u32::from(reset_impulses)) * PASS_INDEX_STRIDE) as u32;
        pass.set_pipeline(&self.narrow_prepare_pipe);
        pass.set_bind_group(0, &ns.prepare_bind, &[]);
        pass.set_bind_group(1, &self.pass_idx_bind, &[reset_off]);
        pass.dispatch_workgroups(1, 1, 1);

        pass.set_pipeline(&self.narrow_dyn_pipe);
        pass.set_bind_group(0, &ns.narrow_dyn_bind, &[]);
        pass.dispatch_workgroups(dyn_groups, 1, 1);

        if has_convex {
            pass.set_pipeline(&self.narrow_convex_pipe);
            pass.set_bind_group(0, &ns.narrow_convex_bind, &[]);
            pass.dispatch_workgroups(dyn_groups, 1, 1);
        }

        if has_static {
            pass.set_pipeline(&self.narrow_static_pipe);
            pass.set_bind_group(0, &ns.narrow_static_bind, &[]);
            pass.dispatch_workgroups(static_groups, 1, 1);

            if has_convex {
                pass.set_pipeline(&self.filter_static_convex_pipe);
                pass.set_bind_group(0, &ns.filter_static_convex_bind, &[]);
                pass.dispatch_workgroups(static_groups, 1, 1);

                pass.set_pipeline(&self.narrow_static_convex_pipe);
                pass.set_bind_group(0, &ns.narrow_static_convex_bind, &[]);
                pass.dispatch_workgroups(static_groups, 1, 1);
            }
        }

        pass.set_pipeline(&self.finalize_narrow_meta_pipe);
        pass.set_bind_group(0, &ns.prepare_bind, &[]);
        pass.dispatch_workgroups(1, 1, 1);

        if active_bodies > 0 {
            pass.set_pipeline(&self.snapshot_vel_pipe);
            pass.set_bind_group(0, &ns.snapshot_vel_bind, &[]);
            pass.dispatch_workgroups(body_groups, 1, 1);
        }

        pass.set_pipeline(&self.init_manifolds_pipe);
        pass.set_bind_group(0, &ns.init_manifolds_bind, &[]);
        pass.dispatch_workgroups(mf_groups, 1, 1);
    }

    fn record_coloring(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        ns: &GpuNarrowSolveBuffers,
        active_bodies: u32,
        max_manifolds: u32,
        max_gs_colors: u32,
        stamp: Option<(&GpuTimer, u32)>,
    ) {
        let body_groups = workgroups(active_bodies).min(MAX_GRID_GROUPS);
        let mf_groups = wide_workgroups(max_manifolds).min(MAX_WIDE_COLOR_GROUPS);
        let par_rounds = parallel_color_rounds(active_bodies, max_gs_colors);

        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("phys_gpu contact coloring"),
            timestamp_writes: ts_both(stamp),
        });
        pass.set_pipeline(&self.color_init_pipe);
        pass.set_bind_group(0, &ns.color_ctrl_bind, &[]);
        pass.dispatch_workgroups(1, 1, 1);

        pass.set_bind_group(0, &ns.color_work_bind, &[]);
        if max_gs_colors > 0 && active_bodies > 0 {
            pass.set_pipeline(&self.color_clear_prio_pipe);
            pass.dispatch_workgroups(body_groups, 1, 1);
        }

        for round in 0..par_rounds {
            let round_off = (u64::from(round) * PASS_INDEX_STRIDE) as u32;
            pass.set_pipeline(&self.color_propose_pipe);
            pass.set_bind_group(1, &self.pass_idx_bind, &[round_off]);
            pass.dispatch_workgroups(mf_groups, 1, 1);

            pass.set_pipeline(&self.color_assign_pipe);
            pass.set_bind_group(1, &self.pass_idx_bind, &[round_off]);
            pass.dispatch_workgroups(mf_groups, 1, 1);
        }

        let tail_off = (u64::from(par_rounds) * PASS_INDEX_STRIDE) as u32;
        pass.set_pipeline(&self.color_tail_pipe);
        pass.set_bind_group(1, &self.pass_idx_bind, &[tail_off]);
        pass.dispatch_workgroups(1, 1, 1);

        pass.set_pipeline(&self.color_copy_jacobi_pipe);
        pass.dispatch_workgroups(mf_groups, 1, 1);
    }

    fn record_solve(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        ns: &GpuNarrowSolveBuffers,
        args: SolveRecordArgs,
        stamp: Option<(&GpuTimer, u32)>,
    ) {
        let SolveRecordArgs {
            active_bodies,
            max_manifolds,
            iterations,
            max_gs_colors,
            post_integrate,
            clear_forces,
        } = args;
        // Any color class is an independent matching on dynamic bodies, so its size is <= active_bodies.
        let solve_groups = workgroups(active_bodies).min(MAX_SOLVE_GROUPS);
        let jacobi_body_groups = wide_workgroups(active_bodies).min(MAX_JACOBI_GROUPS);
        let jacobi_mf_groups = wide_workgroups(max_manifolds).min(MAX_JACOBI_GROUPS);
        let body_groups = workgroups(active_bodies).min(MAX_GRID_GROUPS);
        let mf_groups = workgroups(max_manifolds).min(MAX_COLOR_GROUPS);
        let par_colors = parallel_solve_colors(active_bodies, max_gs_colors);

        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("phys_gpu xpbd solve"),
            timestamp_writes: ts_both(stamp),
        });

        // Clear Jacobi accumulators once; `jacobi_apply` zeroes touched slots in-place after apply.
        if active_bodies > 0 {
            pass.set_pipeline(&self.jacobi_clear_pipe);
            pass.set_bind_group(0, &ns.solve_jacobi_apply_bind, &[]);
            pass.dispatch_workgroups(jacobi_body_groups, 1, 1);
        }

        // Phase 1: XPBD position-error constraint iterations (writes final position-step lambdas).
        for iter in 0..iterations {
            let reverse = (iter & 1) != 0;
            self.record_solve_iteration(
                &mut pass,
                ns,
                SolveIterArgs {
                    active_bodies,
                    solve_groups,
                    jacobi_body_groups,
                    jacobi_mf_groups,
                    max_gs_colors,
                    par_colors,
                    reverse,
                    vel_flags: 0,
                },
            );
        }

        // Emit kinematic impulses from Phase 1 lambdas.
        pass.set_pipeline(&self.emit_impulses_pipe);
        pass.set_bind_group(0, &ns.emit_impulses_bind, &[]);
        pass.dispatch_workgroups(mf_groups, 1, 1);

        // Phase 2: project poses from Phase 1 delta-v and clear forces/torques.
        if active_bodies > 0 {
            let clear_off = (u64::from(u32::from(clear_forces)) * PASS_INDEX_STRIDE) as u32;
            pass.set_pipeline(&self.post_solve_pipe);
            pass.set_bind_group(0, &ns.post_solve_bind, &[]);
            pass.set_bind_group(1, &self.pass_idx_bind, &[clear_off]);
            pass.dispatch_workgroups(body_groups, 1, 1);
        }

        // Phase 3: warm-started inelastic (bias = 0, e = 0) velocity projection after pose update
        // (Macklin 2019 § 3.4). Removes artificial +pen/h launch velocity while preserving full
        // Phase 1 propagation and strict unilateral lambda_total >= 0.
        if post_integrate {
            let vel_iters = iterations.min(2);
            for iter in 0..vel_iters {
                let reverse = (iter & 1) != 0;
                let vel_flags = (1u32 << 6) | (u32::from(iter == 0) << 7);
                self.record_solve_iteration(
                    &mut pass,
                    ns,
                    SolveIterArgs {
                        active_bodies,
                        solve_groups,
                        jacobi_body_groups,
                        jacobi_mf_groups,
                        max_gs_colors,
                        par_colors,
                        reverse,
                        vel_flags,
                    },
                );
            }
        }
    }

    fn record_solve_iteration(
        &self,
        pass: &mut wgpu::ComputePass<'_>,
        ns: &GpuNarrowSolveBuffers,
        args: SolveIterArgs,
    ) {
        let SolveIterArgs {
            active_bodies,
            solve_groups,
            jacobi_body_groups,
            jacobi_mf_groups,
            max_gs_colors,
            par_colors,
            reverse,
            vel_flags,
        } = args;
        let rev_bit = u32::from(reverse) << 5;
        let has_tail = par_colors < max_gs_colors;
        if par_colors > 0 || has_tail {
            pass.set_bind_group(0, &ns.solve_color_bind, &[]);
        }
        if reverse {
            if has_tail {
                let tail_val = par_colors | rev_bit | vel_flags;
                let tail_off = (u64::from(tail_val) * PASS_INDEX_STRIDE) as u32;
                pass.set_pipeline(&self.solve_color_tail_pipe);
                pass.set_bind_group(1, &self.pass_idx_bind, &[tail_off]);
                pass.dispatch_workgroups(1, 1, 1);
            }
            if par_colors > 0 {
                pass.set_pipeline(&self.solve_color_pipe);
                for color in (0..par_colors).rev() {
                    let pass_val = color | rev_bit | vel_flags;
                    let col_off = (u64::from(pass_val) * PASS_INDEX_STRIDE) as u32;
                    pass.set_bind_group(1, &self.pass_idx_bind, &[col_off]);
                    pass.dispatch_workgroups(solve_groups, 1, 1);
                }
            }
        } else {
            if par_colors > 0 {
                pass.set_pipeline(&self.solve_color_pipe);
                for color in 0..par_colors {
                    let pass_val = color | vel_flags;
                    let col_off = (u64::from(pass_val) * PASS_INDEX_STRIDE) as u32;
                    pass.set_bind_group(1, &self.pass_idx_bind, &[col_off]);
                    pass.dispatch_workgroups(solve_groups, 1, 1);
                }
            }
            if has_tail {
                let tail_val = par_colors | vel_flags;
                let tail_off = (u64::from(tail_val) * PASS_INDEX_STRIDE) as u32;
                pass.set_pipeline(&self.solve_color_tail_pipe);
                pass.set_bind_group(1, &self.pass_idx_bind, &[tail_off]);
                pass.dispatch_workgroups(1, 1, 1);
            }
        }

        // Jacobi overflow pass (instant early-out when no contacts overflowed).
        if active_bodies > 0 {
            let j_off = (u64::from(vel_flags) * PASS_INDEX_STRIDE) as u32;
            pass.set_pipeline(&self.jacobi_solve_pipe);
            pass.set_bind_group(0, &ns.solve_jacobi_bind, &[]);
            pass.set_bind_group(1, &self.pass_idx_bind, &[j_off]);
            pass.dispatch_workgroups(jacobi_mf_groups, 1, 1);

            pass.set_pipeline(&self.jacobi_apply_pipe);
            pass.set_bind_group(0, &ns.solve_jacobi_apply_bind, &[]);
            pass.dispatch_workgroups(jacobi_body_groups, 1, 1);
        }
    }

    fn ensure_bindings(
        &self,
        device: &GpuPhysicsDevice,
        bodies: &GpuBodyBuffers,
        bp: &GpuBroadphaseBuffers,
        static_prims: &GpuStaticPrimBuffers,
        ns: &mut GpuNarrowSolveBuffers,
    ) {
        if ns.bound_body_id == bodies.buffer_id()
            && ns.bound_bp_id == bp.buffer_id()
            && ns.bound_static_prim_id == static_prims.buffer_id()
        {
            return;
        }
        let wgpu_dev = &device.render_device().device;
        let src = NsBindSources {
            params: &ns.params,
            bodies,
            bp,
            static_prims,
            narrow_meta: &ns.narrow_meta,
            static_convex_pairs: &ns.static_convex_pairs,
            manifolds: &ns.manifolds,
            prev_linear_vel: &ns.prev_linear_vel,
            prev_angular_vel: &ns.prev_angular_vel,
            color_edges_a: &ns.color_edges_a,
            color_edges_b: &ns.color_edges_b,
            body_max_prio: &ns.body_max_prio,
            color_buf: &ns.color_buf,
            jacobi_accum: &ns.jacobi_accum,
            slot_body_keys: &ns.slot_body_keys,
            impulse_records: &ns.impulse_records,
            impulse_meta: &ns.impulse_meta,
        };
        let bgs = self.build_bind_groups(wgpu_dev, &src);
        ns.prepare_bind = bgs.prepare;
        ns.narrow_dyn_bind = bgs.narrow_dyn;
        ns.narrow_convex_bind = bgs.narrow_convex;
        ns.narrow_static_bind = bgs.narrow_static;
        ns.filter_static_convex_bind = bgs.filter_static_convex;
        ns.narrow_static_convex_bind = bgs.narrow_static_convex;
        ns.snapshot_vel_bind = bgs.snapshot_vel;
        ns.init_manifolds_bind = bgs.init_manifolds;
        ns.color_ctrl_bind = bgs.color_ctrl;
        ns.color_work_bind = bgs.color_work;
        ns.solve_color_bind = bgs.solve_color;
        ns.solve_jacobi_bind = bgs.solve_jacobi;
        ns.solve_jacobi_apply_bind = bgs.solve_jacobi_apply;
        ns.post_solve_bind = bgs.post_solve;
        ns.emit_impulses_bind = bgs.emit_impulses;
        ns.bound_body_id = bodies.buffer_id();
        ns.bound_bp_id = bp.buffer_id();
        ns.bound_static_prim_id = static_prims.buffer_id();
    }

    fn build_bind_groups(&self, device: &wgpu::Device, s: &NsBindSources<'_>) -> NsBindGroups {
        let make = |label: &str, layout: &wgpu::BindGroupLayout, entries: &[wgpu::BindGroupEntry<'_>]| {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some(label),
                layout,
                entries,
            })
        };
        NsBindGroups {
            prepare: make(
                "phys_gpu ns prepare bg",
                &self.prepare_layout,
                &[
                    bind(0, s.params),
                    bind(1, s.bp.pair_meta()),
                    bind(2, s.narrow_meta),
                    bind(3, s.impulse_meta),
                ],
            ),
            narrow_dyn: make(
                "phys_gpu ns narrow_dyn bg",
                &self.narrow_dyn_layout,
                &[
                    bind(0, s.params),
                    bind(1, s.bodies.position()),
                    bind(2, s.bodies.orientation()),
                    bind(3, s.bodies.flags()),
                    bind(4, s.bodies.shape()),
                    bind(5, s.bp.pair_out()),
                    bind(6, s.manifolds),
                    bind(7, s.narrow_meta),
                ],
            ),
            narrow_convex: make(
                "phys_gpu ns narrow_convex bg",
                &self.narrow_convex_layout,
                &[
                    bind(0, s.params),
                    bind(1, s.bodies.position()),
                    bind(2, s.bodies.orientation()),
                    bind(3, s.bodies.flags()),
                    bind(4, s.bodies.shape()),
                    bind(5, s.bodies.convex_vertices()),
                    bind(6, s.bp.pair_out()),
                    bind(7, s.manifolds),
                    bind(8, s.narrow_meta),
                ],
            ),
            narrow_static: make(
                "phys_gpu ns narrow_static bg",
                &self.narrow_static_layout,
                &[
                    bind(0, s.params),
                    bind(1, s.bodies.position()),
                    bind(2, s.bodies.orientation()),
                    bind(3, s.bodies.flags()),
                    bind(4, s.bodies.shape()),
                    bind(5, s.bp.static_pair_out()),
                    bind(6, s.static_prims.prims()),
                    bind(7, s.manifolds),
                    bind(8, s.narrow_meta),
                ],
            ),
            filter_static_convex: make(
                "phys_gpu ns filter_static_convex bg",
                &self.filter_static_convex_layout,
                &[
                    bind(0, s.params),
                    bind(1, s.bodies.flags()),
                    bind(2, s.bp.static_pair_out()),
                    bind(3, s.static_convex_pairs),
                    bind(4, s.narrow_meta),
                ],
            ),
            narrow_static_convex: make(
                "phys_gpu ns narrow_static_convex bg",
                &self.narrow_static_convex_layout,
                &[
                    bind(0, s.params),
                    bind(1, s.bodies.position()),
                    bind(2, s.bodies.orientation()),
                    bind(3, s.bodies.shape()),
                    bind(4, s.bodies.convex_vertices()),
                    bind(5, s.static_convex_pairs),
                    bind(6, s.static_prims.prims()),
                    bind(7, s.manifolds),
                    bind(8, s.narrow_meta),
                ],
            ),
            snapshot_vel: make(
                "phys_gpu ns snapshot_vel bg",
                &self.snapshot_vel_layout,
                &[
                    bind(0, s.params),
                    bind(1, s.bodies.linear_velocity()),
                    bind(2, s.bodies.angular_velocity()),
                    bind(3, s.prev_linear_vel),
                    bind(4, s.prev_angular_vel),
                ],
            ),
            init_manifolds: make(
                "phys_gpu ns init_manifolds bg",
                &self.init_manifolds_layout,
                &[
                    bind(0, s.params),
                    bind(1, s.bodies.position()),
                    bind(2, s.bodies.orientation()),
                    bind(3, s.bodies.linear_velocity()),
                    bind(4, s.bodies.angular_velocity()),
                    bind(5, s.bodies.flags()),
                    bind(6, s.manifolds),
                    bind(7, s.narrow_meta),
                    bind(8, s.color_edges_a),
                ],
            ),
            color_ctrl: make(
                "phys_gpu ns color_ctrl bg",
                &self.color_ctrl_layout,
                &[bind(0, s.params), bind(1, s.color_buf), bind(2, s.narrow_meta)],
            ),
            color_work: make(
                "phys_gpu ns color_work bg",
                &self.color_work_layout,
                &[
                    bind(0, s.params),
                    bind(1, s.color_edges_a),
                    bind(2, s.color_edges_b),
                    bind(3, s.body_max_prio),
                    bind(4, s.color_buf),
                ],
            ),
            solve_color: make(
                "phys_gpu ns solve_color bg",
                &self.solve_color_layout,
                &[
                    bind(0, s.params),
                    bind(1, s.bodies.position()),
                    bind(2, s.bodies.orientation()),
                    bind(3, s.bodies.linear_velocity()),
                    bind(4, s.bodies.angular_velocity()),
                    bind(5, s.bodies.inv_mass_inertia()),
                    bind(6, s.manifolds),
                    bind(7, s.color_buf),
                ],
            ),
            solve_jacobi: make(
                "phys_gpu ns solve_jacobi bg",
                &self.solve_jacobi_layout,
                &[
                    bind(0, s.params),
                    bind(1, s.bodies.position()),
                    bind(2, s.bodies.orientation()),
                    bind(3, s.bodies.linear_velocity()),
                    bind(4, s.bodies.angular_velocity()),
                    bind(5, s.bodies.inv_mass_inertia()),
                    bind(6, s.manifolds),
                    bind(7, s.color_buf),
                    bind(8, s.jacobi_accum),
                ],
            ),
            solve_jacobi_apply: make(
                "phys_gpu ns solve_jacobi_apply bg",
                &self.solve_jacobi_apply_layout,
                &[
                    bind(0, s.params),
                    bind(1, s.jacobi_accum),
                    bind(2, s.bodies.linear_velocity()),
                    bind(3, s.bodies.angular_velocity()),
                    bind(4, s.color_buf),
                ],
            ),
            post_solve: make(
                "phys_gpu ns post_solve bg",
                &self.post_solve_layout,
                &[
                    bind(0, s.params),
                    bind(1, s.bodies.position()),
                    bind(2, s.bodies.orientation()),
                    bind(3, s.bodies.linear_velocity()),
                    bind(4, s.bodies.angular_velocity()),
                    bind(5, s.prev_linear_vel),
                    bind(6, s.prev_angular_vel),
                    bind(7, s.bodies.flags()),
                    bind(8, s.bodies.dynamics()),
                ],
            ),
            emit_impulses: make(
                "phys_gpu ns emit_impulses bg",
                &self.emit_impulses_layout,
                &[
                    bind(0, s.params),
                    bind(1, s.manifolds),
                    bind(2, s.slot_body_keys),
                    bind(3, s.impulse_records),
                    bind(4, s.impulse_meta),
                    bind(5, s.narrow_meta),
                ],
            ),
        }
    }
}

struct NsBindSources<'a> {
    params: &'a wgpu::Buffer,
    bodies: &'a GpuBodyBuffers,
    bp: &'a GpuBroadphaseBuffers,
    static_prims: &'a GpuStaticPrimBuffers,
    narrow_meta: &'a wgpu::Buffer,
    static_convex_pairs: &'a wgpu::Buffer,
    manifolds: &'a wgpu::Buffer,
    prev_linear_vel: &'a wgpu::Buffer,
    prev_angular_vel: &'a wgpu::Buffer,
    color_edges_a: &'a wgpu::Buffer,
    color_edges_b: &'a wgpu::Buffer,
    body_max_prio: &'a wgpu::Buffer,
    color_buf: &'a wgpu::Buffer,
    jacobi_accum: &'a wgpu::Buffer,
    slot_body_keys: &'a wgpu::Buffer,
    impulse_records: &'a wgpu::Buffer,
    impulse_meta: &'a wgpu::Buffer,
}

struct NsBindGroups {
    prepare: wgpu::BindGroup,
    narrow_dyn: wgpu::BindGroup,
    narrow_convex: wgpu::BindGroup,
    narrow_static: wgpu::BindGroup,
    filter_static_convex: wgpu::BindGroup,
    narrow_static_convex: wgpu::BindGroup,
    snapshot_vel: wgpu::BindGroup,
    init_manifolds: wgpu::BindGroup,
    color_ctrl: wgpu::BindGroup,
    color_work: wgpu::BindGroup,
    solve_color: wgpu::BindGroup,
    solve_jacobi: wgpu::BindGroup,
    solve_jacobi_apply: wgpu::BindGroup,
    post_solve: wgpu::BindGroup,
    emit_impulses: wgpu::BindGroup,
}

fn parallel_color_rounds(active_bodies: u32, max_gs_colors: u32) -> u32 {
    if active_bodies <= 256 {
        0
    } else if active_bodies <= 4096 {
        max_gs_colors.min(8)
    } else if active_bodies <= 24_576 {
        max_gs_colors.min(12)
    } else {
        max_gs_colors.min(18)
    }
}

fn parallel_solve_colors(active_bodies: u32, max_gs_colors: u32) -> u32 {
    if active_bodies <= 256 {
        0
    } else if active_bodies <= 4096 {
        max_gs_colors.min(10)
    } else if active_bodies <= 24_576 {
        max_gs_colors.min(16)
    } else {
        max_gs_colors.min(24)
    }
}

fn workgroups(threads: u32) -> u32 {
    threads.div_ceil(WORKGROUP_SIZE).max(1)
}

fn wide_workgroups(threads: u32) -> u32 {
    threads.div_ceil(WIDE_WORKGROUP_SIZE).max(1)
}

fn ts_both(stamp: Option<(&GpuTimer, u32)>) -> Option<wgpu::ComputePassTimestampWrites<'_>> {
    stamp.map(|(timer, slot)| wgpu::ComputePassTimestampWrites {
        query_set: timer.query_set(),
        beginning_of_pass_write_index: Some(slot),
        end_of_pass_write_index: Some(slot + 1),
    })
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

fn bytes_to_u32_vec(bytes: &[u8]) -> Result<Vec<u32>, GpuPhysicsError> {
    let (chunks, rest) = bytes.as_chunks::<4>();
    if !rest.is_empty() {
        return Err(GpuPhysicsError::ComputeUnavailable);
    }
    Ok(chunks.iter().copied().map(u32::from_le_bytes).collect())
}

fn cast_pod_vec<T: bytemuck::Pod>(bytes: &[u8]) -> Result<Vec<T>, GpuPhysicsError> {
    let elem = core::mem::size_of::<T>();
    if elem == 0 || !bytes.len().is_multiple_of(elem) {
        return Err(GpuPhysicsError::ComputeUnavailable);
    }
    let count = bytes.len() / elem;
    let mut out = vec![T::zeroed(); count];
    bytemuck::cast_slice_mut(&mut out).copy_from_slice(bytes);
    Ok(out)
}
