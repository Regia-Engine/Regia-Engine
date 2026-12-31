// SPDX-License-Identifier: MPL-2.0
//! Learned GPU cloth incremental-potential solver seam, shared buffer layouts, CPU `f64` reference
//! energies, and optional `wgpu` compute kernels (`cloth-gpu` feature; spec 55 § 11, ADR-15602,
//! ADR-15607).
//!
//! # Architecture and layering
//!
//! - This module lives in `regia_physics::cloth::learned` (Layer 2). Without the `cloth-gpu`
//!   feature it has zero `wgpu` or `bytemuck` dependency so dedicated-server builds remain
//!   GPU-free while the shared types, buffer layouts, fixed-point codecs, and CPU `f64` reference
//!   remain available on every target.
//! - Every parallel accumulation across the energy, contact, and network stages uses signed 64-bit
//!   `Q31.32` fixed point emulated with two `atomic<u32>` words `(lo, hi)` so reductions are
//!   bit-identical regardless of GPU thread scheduling and require only core WGSL (no `atomic<i64>`
//!   and no float atomics).
//! - Cloth simulated by the learned GPU solver is cosmetic presentation state: outside the
//!   authoritative physics state digest, never replicated, and never read by gameplay queries
//!   (ADR-15602).
//!
//! # Planned agent-protocol surface
//!
//! Character integration wires this solver into the `physics.cloth_*` agent-protocol namespace
//! (`docs/specs/55-cloth-and-soft-body.md` § 11.11):
//!
//! - `physics.cloth_inspect`: extended per-solver telemetry (`solver`, `requested_solver`,
//!   `iterations`, `iteration_budget`, `fallback_level`, `fallback_reason`, `residual`,
//!   `intersections` via optional `check_intersections`, `gpu_ms`, `replay_digest`, `dat_enabled`,
//!   `dat_truncations`, `broad_phase_refreshes`, `nan_faults`) and top-level `learned_budget`.
//! - `physics.cloth_set_params`: patch keys `solver`, `learned_iterations`, `dat`, and
//!   `learned_max_distance`.
//! - `physics.cloth_set_budget`: runtime control over `max_gpu_ms` and `max_learned_characters`.

use glam::{DMat3, DVec3, Vec3};
use thiserror::Error;

pub mod ref_energy;

#[cfg(feature = "cloth-gpu")]
pub mod gpu_energy;

// Additional learned-cloth submodules (contact/LBVH/DAT, network/weights/solver/guard) append
// their `pub mod` lines below this seam.
pub mod contact;
pub mod dat;
pub mod guard;
pub mod lbvh;
pub mod net;
pub mod solver;
pub mod weights;

/// Fixed compute workgroup size across all learned-cloth WGSL shaders (`@workgroup_size(64, 1, 1)`).
pub const WORKGROUP_SIZE: u32 = 64;

/// Maximum vertex count per learned-cloth garment (spec 55 § 11.2).
pub const MAX_LEARNED_VERTICES: usize = 65_535;

/// Maximum storage buffer bindings permitted in any learned-cloth compute stage (spec 55 § 11.9).
pub const MAX_STORAGE_BUFFERS_PER_STAGE: usize = 8;

/// Maximum workgroup shared memory in bytes permitted in any learned-cloth compute stage (16 KiB).
pub const MAX_WORKGROUP_MEMORY_BYTES: usize = 16_384;

/// Number of `atomic<u32>` words per vertex in the `Q31.32` gradient accumulator (`(lo, hi)` × 3 axes).
pub const GRAD_ACC_WORDS_PER_VERTEX: usize = 6;

/// Number of `atomic<u32>` words in the shared solver status buffer (`status[0]` holds flags).
pub const STATUS_WORDS: usize = 4;

/// Fixed-point scale factor (`2^32`) for signed `Q31.32` dual-`atomic<u32>` reductions.
pub const Q31_32_SCALE: f64 = 4_294_967_296.0;

/// Per-contribution magnitude clamp (`2^20`) before `Q31.32` encoding.
///
/// Allows up to 2,047 maximum-magnitude contributions per vertex without overflowing signed 64-bit
/// `Q31.32`. Hitting this clamp sets [`FLAG_ACCUM_CLAMPED`] without tripping [`FLAG_EXPLOSION`].
pub const Q31_32_CLAMP_MAX: f32 = 1_048_576.0;

/// Minimum per-vertex mass in kilograms (`max(vertex_area * density, 1e-6)`).
pub const MIN_VERTEX_MASS: f32 = 1e-6;

/// Determinant threshold (`det_0 = 1e-20`) below which membrane stretch uses its `C^1` linear extension.
pub const STRETCH_DET_EPS: f64 = 1e-20;

/// Square root of [`STRETCH_DET_EPS`] (`J_0 = 1e-10`).
pub const STRETCH_J0: f64 = 1e-10;

/// Minimum edge/normal length below which a dihedral bending hinge is skipped as degenerate.
pub const BEND_DEGENERATE_EPS: f64 = 1e-6;

/// Minimum distance threshold for positive-rest-length stitch gradients (avoids `0/0` at coincidence).
pub const STITCH_DEGENERATE_EPS: f64 = 1e-7;

/// Default substep duration in seconds (`1 / 300 s`, 5 substeps per 60 Hz frame).
pub const DEFAULT_DT: f32 = 1.0 / 300.0;

/// Default gravitational acceleration vector in m/s².
pub const DEFAULT_GRAVITY: [f32; 3] = [0.0, -9.81, 0.0];

/// Default membrane shear stiffness (`tri_ke`, N/m).
pub const DEFAULT_TRI_KE: f32 = 10.0;

/// Default membrane area stiffness (`tri_ka`, N/m; `bulk = tri_ka + tri_ke = 30.0`).
pub const DEFAULT_TRI_KA: f32 = 20.0;

/// Default hinge bending stiffness (`edge_ke`, N).
pub const DEFAULT_EDGE_KE: f32 = 1e-3;

/// Default surface mass density in kg/m².
pub const DEFAULT_DENSITY: f32 = 0.2;

/// Default runtime stitch spring stiffness in N/m.
pub const DEFAULT_STITCH_STIFFNESS: f32 = 1000.0;

/// Default soft pose-attachment stiffness in N/m.
pub const DEFAULT_ATTACH_STIFFNESS: f32 = 500.0;

/// Default contact penalty stiffness in N/m.
pub const DEFAULT_CONTACT_STIFFNESS: f32 = 1000.0;

/// Default per-vertex contact radius in meters.
pub const DEFAULT_CONTACT_RADIUS: f32 = 0.002;

/// Default Coulomb friction coefficient.
pub const DEFAULT_FRICTION: f32 = 0.6;

/// Default IPC friction velocity mollifier threshold in m/s (`eps_v = friction_eps * dt`).
pub const DEFAULT_FRICTION_EPS: f32 = 0.01;

/// Default broad-phase query radius in meters.
pub const DEFAULT_QUERY_RADIUS: f32 = 0.02;

/// Default Divide-and-Truncate (DAT) safety fraction `gamma`.
pub const DEFAULT_DAT_GAMMA: f32 = 0.85;

/// Default reference-ball truncation radius (`0.5 * gamma * query_radius = 0.0085 m`).
pub const DEFAULT_TRUNCATION_RADIUS: f32 = 0.5 * DEFAULT_DAT_GAMMA * DEFAULT_QUERY_RADIUS;

/// Default broad-phase refresh displacement radius (`0.8 * truncation_radius = 0.0068 m`).
pub const DEFAULT_REFRESH_RADIUS: f32 = 0.8 * DEFAULT_TRUNCATION_RADIUS;

/// Default free-vertex gradient RMS epsilon.
pub const DEFAULT_RMS_EPS: f32 = 1e-8;

/// Default `LayerNorm` epsilon.
pub const DEFAULT_LAYERNORM_EPS: f32 = 1e-5;

/// Default per-axis initial `log_scale` at substep start (`ln(1e-3)`).
pub const DEFAULT_LOG_SCALE_INIT: [f32; 3] = [-6.907_755_4; 3];

/// Lower clamp on per-axis `log_scale`.
pub const MIN_LOG_SCALE: f32 = -20.0;

/// Status bit: any non-finite (`NaN` or `±Inf`) value encountered in positions, inputs, gradients,
/// network activations, or `log_scale`.
pub const FLAG_NON_FINITE: u32 = 1 << 0;

/// Status bit: vertex displacement `> 0.5 m` in one substep or edge stretch ratio `> 5.0`.
pub const FLAG_EXPLOSION: u32 = 1 << 1;

/// Diagnostic status bit: a `Q31.32` accumulation contribution hit [`Q31_32_CLAMP_MAX`].
pub const FLAG_ACCUM_CLAMPED: u32 = 1 << 2;

/// Status bit: DAT clipped a step (`alpha < 1.0`) or displacement reached `refresh_radius`,
/// requesting a broad-phase refresh before the next iteration.
pub const FLAG_REFRESH_NEEDED: u32 = 1 << 3;

/// All WGSL energy-gradient compute shaders as `(filename, source)` pairs.
///
/// Every file uses core WGSL with `@workgroup_size(64, 1, 1)`, at most 8 storage buffers, at most
/// 16 KiB workgroup memory, zero float atomics, and zero `atomic<i64>`.
pub const ENERGY_SHADERS: &[(&str, &str)] = &[
    ("energy-clear.wgsl", include_str!("shaders/energy-clear.wgsl")),
    ("energy-nodal.wgsl", include_str!("shaders/energy-nodal.wgsl")),
    ("energy-stretch.wgsl", include_str!("shaders/energy-stretch.wgsl")),
    ("energy-bend.wgsl", include_str!("shaders/energy-bend.wgsl")),
    ("energy-stitch.wgsl", include_str!("shaders/energy-stitch.wgsl")),
    ("energy-tet.wgsl", include_str!("shaders/energy-tet.wgsl")),
    ("energy-resolve.wgsl", include_str!("shaders/energy-resolve.wgsl")),
];

/// Uniform parameters shared by all energy-gradient compute shaders (WGSL `EnergyParams`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
#[cfg_attr(feature = "cloth-gpu", derive(bytemuck::Pod, bytemuck::Zeroable))]
pub struct GpuEnergyParams {
    /// `[vertex_count, triangle_count, hinge_count, stitch_count]`.
    pub counts0: [u32; 4],
    /// `[tet_count, reserved0, reserved1, reserved2]`.
    pub counts1: [u32; 4],
    /// `[gravity.x, gravity.y, gravity.z, inv_dt_sq]` where `inv_dt_sq = 1.0 / (dt * dt)`.
    pub gravity_inv_dt_sq: [f32; 4],
    /// `[attach_stiffness, dt, wind_scale, reserved]`.
    pub scalar_params: [f32; 4],
}

/// Static per-vertex physical properties and flags in GPU storage (WGSL `VertexStatic`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
#[cfg_attr(feature = "cloth-gpu", derive(bytemuck::Pod, bytemuck::Zeroable))]
pub struct GpuVertexStatic {
    /// `[mass, attach_weight, contact_radius, friction]`.
    pub phys: [f32; 4],
    /// `[pin (0 or 1), layer_index, reserved0, reserved1]`.
    pub flags_layer: [u32; 4],
}

/// Dynamic per-vertex substep kinematics and forces in GPU storage (WGSL `VertexKinematics`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
#[cfg_attr(feature = "cloth-gpu", derive(bytemuck::Pod, bytemuck::Zeroable))]
pub struct GpuVertexKinematics {
    /// Inertial prediction `[x_inertial.x, y, z, o.x]`; `o` is the offset from the pose target to
    /// the point the attachment pulls to, zero without slack and damping.
    pub x_inertial: [f32; 4],
    /// Interpolated pose target `[t.x, t.y, t.z, o.y]`.
    pub pose_target: [f32; 4],
    /// Lagged aerodynamic wind force `[f_wind.x, y, z, o.z]`.
    pub f_wind: [f32; 4],
}

/// Cooked triangle membrane element in GPU storage (WGSL `TriangleElem`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
#[cfg_attr(feature = "cloth-gpu", derive(bytemuck::Pod, bytemuck::Zeroable))]
pub struct GpuTriangle {
    /// `[i, j, k, layer_index]`.
    pub indices: [u32; 4],
    /// Inverse 2×2 rest-shape matrix `[dm00, dm01, dm10, dm11]`.
    pub dm_inv: [f32; 4],
    /// `[area, mu (tri_ke), bulk (tri_ka + tri_ke), reserved]`.
    pub mat: [f32; 4],
}

/// Cooked interior dihedral hinge in GPU storage (WGSL `HingeElem`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
#[cfg_attr(feature = "cloth-gpu", derive(bytemuck::Pod, bytemuck::Zeroable))]
pub struct GpuHinge {
    /// `[v0, v1, v2, v3]` with shared edge `(v2, v3)` and opposite wings `v0, v1`.
    pub indices: [u32; 4],
    /// `[rest_length, rest_angle (theta_0), edge_ke, reserved]`.
    pub params: [f32; 4],
}

/// Cooked runtime stitch spring in GPU storage (WGSL `StitchElem`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
#[cfg_attr(feature = "cloth-gpu", derive(bytemuck::Pod, bytemuck::Zeroable))]
pub struct GpuStitch {
    /// `[u, v, reserved0, reserved1]`.
    pub indices: [u32; 4],
    /// `[rest_length, stiffness, reserved0, reserved1]`.
    pub params: [f32; 4],
}

/// Cooked Stable Neo-Hookean tetrahedron in GPU storage (WGSL `TetElem`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
#[cfg_attr(feature = "cloth-gpu", derive(bytemuck::Pod, bytemuck::Zeroable))]
pub struct GpuTet {
    /// `[v0, v1, v2, v3]`.
    pub indices: [u32; 4],
    /// Column 0 of `D_m_tet` plus rest volume: `[dm00, dm10, dm20, rest_volume]`.
    pub dm_col0_vol: [f32; 4],
    /// Column 1 of `D_m_tet` plus shear modulus: `[dm01, dm11, dm21, mu]`.
    pub dm_col1_mu: [f32; 4],
    /// Column 2 of `D_m_tet` plus first Lamé parameter: `[dm02, dm12, dm22, lambda]`.
    pub dm_col2_lambda: [f32; 4],
}

// Compile-time layout guarantees matching WGSL struct sizes (multiples of 16 bytes).
const _: () = assert!(std::mem::size_of::<GpuEnergyParams>() == 64);
const _: () = assert!(std::mem::size_of::<GpuVertexStatic>() == 32);
const _: () = assert!(std::mem::size_of::<GpuVertexKinematics>() == 48);
const _: () = assert!(std::mem::size_of::<GpuTriangle>() == 48);
const _: () = assert!(std::mem::size_of::<GpuHinge>() == 32);
const _: () = assert!(std::mem::size_of::<GpuStitch>() == 32);
const _: () = assert!(std::mem::size_of::<GpuTet>() == 64);

/// Errors returned by learned-cloth mesh validation and GPU energy evaluation.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LearnedEnergyError {
    /// The garment topology or parameters are invalid.
    #[error("invalid learned-cloth energy mesh: {0}")]
    InvalidMesh(String),
    /// A dynamic per-vertex slice length does not match the mesh vertex count.
    #[error("learned-cloth state length mismatch for {field}: expected {expected}, got {actual}")]
    StateLengthMismatch {
        /// Name of the mismatched state buffer.
        field: &'static str,
        /// Mesh vertex count.
        expected: usize,
        /// Supplied slice length.
        actual: usize,
    },
    /// The active GPU adapter does not meet the minimum compute limits of spec 55 § 11.9.
    #[error("GPU device does not support learned cloth compute: {0}")]
    DeviceUnsupported(String),
    /// Dispatch exceeds the `65,535` workgroup dimension limit.
    #[error("learned-cloth dispatch requires {0} workgroups (maximum 65535)")]
    DispatchTooLarge(u32),
    /// GPU staging buffer readback failed.
    #[error("learned-cloth GPU readback failed: {0}")]
    ReadBack(String),
}

impl LearnedEnergyError {
    /// Lowercase ASCII error code for agent-protocol reporting.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidMesh(_) => "cloth_gpu_invalid_mesh",
            Self::StateLengthMismatch { .. } => "cloth_gpu_state_mismatch",
            Self::DeviceUnsupported(_) => "cloth_gpu_unavailable",
            Self::DispatchTooLarge(_) => "cloth_gpu_dispatch_too_large",
            Self::ReadBack(_) => "cloth_gpu_readback",
        }
    }
}

/// Static per-vertex data for the learned-cloth incremental potential.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LearnedVertex {
    /// Vertex mass in kilograms (clamped to at least [`MIN_VERTEX_MASS`]).
    pub mass: f32,
    /// Soft pose-attachment weight in `[0.0, 1.0]`.
    pub attach: f32,
    /// Per-vertex contact radius in meters.
    pub contact_radius: f32,
    /// Per-vertex Coulomb friction coefficient.
    pub friction: f32,
    /// Whether this vertex is kinematically pinned to its pose target.
    pub pin: bool,
    /// Garment layer index (`0` = innermost).
    pub layer: u8,
}

impl Default for LearnedVertex {
    fn default() -> Self {
        Self {
            mass: MIN_VERTEX_MASS,
            attach: 0.0,
            contact_radius: DEFAULT_CONTACT_RADIUS,
            friction: DEFAULT_FRICTION,
            pin: false,
            layer: 0,
        }
    }
}

impl LearnedVertex {
    /// Packs this vertex into its GPU storage layout.
    #[must_use]
    pub fn to_gpu(self) -> GpuVertexStatic {
        GpuVertexStatic {
            phys: [
                self.mass.max(MIN_VERTEX_MASS),
                self.attach,
                self.contact_radius,
                self.friction,
            ],
            flags_layer: [u32::from(self.pin), u32::from(self.layer), 0, 0],
        }
    }
}

/// Cooked membrane triangle for the learned-cloth stretch energy.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LearnedTriangle {
    /// Vertex indices `(i, j, k)`.
    pub indices: [u32; 3],
    /// Garment layer index.
    pub layer: u8,
    /// 2×2 inverse rest-shape matrix `[dm00, dm01, dm10, dm11]`.
    pub dm_inv: [f32; 4],
    /// Rest area in m² (`> 0`).
    pub area: f32,
    /// Membrane shear modulus times thickness (`tri_ke`, N/m).
    pub mu: f32,
    /// Membrane bulk parameter (`tri_ka + tri_ke`, N/m).
    pub bulk: f32,
}

impl LearnedTriangle {
    /// Builds a membrane triangle from 2D pattern coordinates in meters.
    ///
    /// Returns `None` if the pattern triangle has near-zero area (`2 * area <= 1e-12`).
    #[must_use]
    pub fn from_rest_2d(
        indices: [u32; 3],
        layer: u8,
        pattern: [[f64; 2]; 3],
        tri_ke: f32,
        tri_ka: f32,
    ) -> Option<Self> {
        let a = pattern[1][0] - pattern[0][0];
        let c = pattern[1][1] - pattern[0][1];
        let b = pattern[2][0] - pattern[0][0];
        let d = pattern[2][1] - pattern[0][1];
        let det = a * d - b * c;
        if !det.is_finite() || det.abs() <= 1e-12 {
            return None;
        }
        let inv_det = 1.0 / det;
        let area = 0.5 * det.abs();
        Some(Self {
            indices,
            layer,
            dm_inv: [
                (d * inv_det) as f32,
                (-b * inv_det) as f32,
                (-c * inv_det) as f32,
                (a * inv_det) as f32,
            ],
            area: area as f32,
            mu: tri_ke,
            bulk: tri_ka + tri_ke,
        })
    }

    /// Builds a membrane triangle by projecting its 3D rest positions into an orthonormal tangent frame.
    ///
    /// Returns `None` if any vertex index is out of bounds or the rest triangle is degenerate.
    #[must_use]
    pub fn from_rest_3d(
        indices: [u32; 3],
        layer: u8,
        rest_positions: &[Vec3],
        tri_ke: f32,
        tri_ka: f32,
    ) -> Option<Self> {
        let p0 = rest_positions.get(indices[0] as usize)?.as_dvec3();
        let p1 = rest_positions.get(indices[1] as usize)?.as_dvec3();
        let p2 = rest_positions.get(indices[2] as usize)?.as_dvec3();
        let e1 = p1 - p0;
        let e2 = p2 - p0;
        let l1 = e1.length();
        let n = e1.cross(e2);
        let double_area = n.length();
        if !l1.is_finite() || !double_area.is_finite() || l1 <= 1e-9 || double_area <= 1e-12 {
            return None;
        }
        let u_axis = e1 / l1;
        let v_axis = (n / double_area).cross(u_axis);
        let pattern = [[0.0, 0.0], [l1, 0.0], [e2.dot(u_axis), e2.dot(v_axis)]];
        Self::from_rest_2d(indices, layer, pattern, tri_ke, tri_ka)
    }

    /// Packs this triangle into its GPU storage layout.
    #[must_use]
    pub fn to_gpu(self) -> GpuTriangle {
        GpuTriangle {
            indices: [
                self.indices[0],
                self.indices[1],
                self.indices[2],
                u32::from(self.layer),
            ],
            dm_inv: self.dm_inv,
            mat: [self.area, self.mu, self.bulk, 0.0],
        }
    }
}

/// Computes the signed dihedral angle in `(-pi, pi]` for hinge `(x0, x1, x2, x3)` with shared edge
/// `(x2, x3)` and opposite wing vertices `x0, x1`, matching spec 55 § 11.3.
///
/// Returns `None` when any edge or face normal has length `< BEND_DEGENERATE_EPS`.
#[must_use]
pub fn signed_dihedral_angle_f64(x0: DVec3, x1: DVec3, x2: DVec3, x3: DVec3) -> Option<f64> {
    let a = x2 - x0;
    let b = x3 - x0;
    let c = x3 - x1;
    let d = x2 - x1;
    let e = x3 - x2;
    let l = e.length();
    let n1 = a.cross(b);
    let n2 = c.cross(d);
    let n1_len = n1.length();
    let n2_len = n2.length();
    if l < BEND_DEGENERATE_EPS
        || n1_len < BEND_DEGENERATE_EPS
        || n2_len < BEND_DEGENERATE_EPS
        || a.length() < BEND_DEGENERATE_EPS
        || b.length() < BEND_DEGENERATE_EPS
        || c.length() < BEND_DEGENERATE_EPS
        || d.length() < BEND_DEGENERATE_EPS
    {
        return None;
    }
    let sin_part = n1.cross(n2).dot(e) / l;
    let cos_part = n1.dot(n2);
    Some(sin_part.atan2(cos_part))
}

/// Cooked interior dihedral hinge for the learned-cloth bending energy.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LearnedHinge {
    /// Vertex indices `[v0, v1, v2, v3]` with shared edge `(v2, v3)` and opposite wings `v0, v1`.
    pub indices: [u32; 4],
    /// Rest length of shared edge `(v2, v3)` in meters.
    pub rest_length: f32,
    /// Rest signed dihedral angle `theta_0` in `(-pi, pi]` radians (`0.0` for flat rest).
    pub rest_angle: f32,
    /// Hinge bending stiffness (`edge_ke`, N).
    pub edge_ke: f32,
}

impl LearnedHinge {
    /// Builds a hinge from 3D rest positions, measuring both `rest_length` and signed `rest_angle`.
    ///
    /// Returns `None` if any vertex index is out of bounds or the rest hinge is degenerate.
    #[must_use]
    pub fn from_rest_3d(indices: [u32; 4], rest_positions: &[Vec3], edge_ke: f32) -> Option<Self> {
        let x0 = rest_positions.get(indices[0] as usize)?.as_dvec3();
        let x1 = rest_positions.get(indices[1] as usize)?.as_dvec3();
        let x2 = rest_positions.get(indices[2] as usize)?.as_dvec3();
        let x3 = rest_positions.get(indices[3] as usize)?.as_dvec3();
        let rest_angle = signed_dihedral_angle_f64(x0, x1, x2, x3)? as f32;
        let rest_length = (x3 - x2).length() as f32;
        Some(Self {
            indices,
            rest_length,
            rest_angle,
            edge_ke,
        })
    }

    /// Packs this hinge into its GPU storage layout.
    #[must_use]
    pub fn to_gpu(self) -> GpuHinge {
        GpuHinge {
            indices: self.indices,
            params: [self.rest_length, self.rest_angle, self.edge_ke, 0.0],
        }
    }
}

/// Cooked runtime stitch spring between two garment vertices.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LearnedStitch {
    /// First stitched vertex index.
    pub u: u32,
    /// Second stitched vertex index.
    pub v: u32,
    /// Rest length in meters (`>= 0.0`).
    pub rest_length: f32,
    /// Spring stiffness in N/m (`>= 0.0`).
    pub stiffness: f32,
}

impl LearnedStitch {
    /// Packs this stitch into its GPU storage layout.
    #[must_use]
    pub fn to_gpu(self) -> GpuStitch {
        GpuStitch {
            indices: [self.u, self.v, 0, 0],
            params: [self.rest_length, self.stiffness, 0.0, 0.0],
        }
    }
}

/// Cooked Stable Neo-Hookean volumetric tetrahedron (Smith et al. 2018).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LearnedTet {
    /// Vertex indices `[v0, v1, v2, v3]`.
    pub indices: [u32; 4],
    /// Inverse 3×3 rest edge matrix `D_m_tet` stored column-major (`dm_inv[col][row]`).
    pub dm_inv: [[f32; 3]; 3],
    /// Positive rest volume `V_0` in m³.
    pub rest_volume: f32,
    /// Second Lamé parameter (shear modulus `mu`).
    pub mu: f32,
    /// First Lamé parameter (`lambda > 0`).
    pub lambda: f32,
}

impl LearnedTet {
    /// Builds a Stable Neo-Hookean tetrahedron from 3D rest positions, Young's modulus `E` (Pa),
    /// and Poisson ratio `nu` (`-1 < nu < 0.5`).
    ///
    /// Returns `None` if indices are out of bounds, the rest volume is near zero, or material
    /// parameters yield invalid Lamé constants (`E <= 0`, `nu <= 0`, `nu >= 0.5`).
    #[must_use]
    pub fn from_rest_3d(
        indices: [u32; 4],
        rest_positions: &[Vec3],
        youngs_modulus: f32,
        poisson_ratio: f32,
    ) -> Option<Self> {
        let e_mod = f64::from(youngs_modulus);
        let nu = f64::from(poisson_ratio);
        if !e_mod.is_finite() || !nu.is_finite() || e_mod <= 0.0 || nu <= 0.0 || nu >= 0.5 {
            return None;
        }
        let x0 = rest_positions.get(indices[0] as usize)?.as_dvec3();
        let x1 = rest_positions.get(indices[1] as usize)?.as_dvec3();
        let x2 = rest_positions.get(indices[2] as usize)?.as_dvec3();
        let x3 = rest_positions.get(indices[3] as usize)?.as_dvec3();
        let ds = DMat3::from_cols(x1 - x0, x2 - x0, x3 - x0);
        let det = ds.determinant();
        if !det.is_finite() || det.abs() <= 1e-12 {
            return None;
        }
        let dm = ds.inverse();
        let rest_volume = (det.abs() / 6.0) as f32;
        let mu = (e_mod / (2.0 * (1.0 + nu))) as f32;
        let lambda = (e_mod * nu / ((1.0 + nu) * (1.0 - 2.0 * nu))) as f32;
        Some(Self {
            indices,
            dm_inv: [
                [dm.x_axis.x as f32, dm.x_axis.y as f32, dm.x_axis.z as f32],
                [dm.y_axis.x as f32, dm.y_axis.y as f32, dm.y_axis.z as f32],
                [dm.z_axis.x as f32, dm.z_axis.y as f32, dm.z_axis.z as f32],
            ],
            rest_volume,
            mu,
            lambda,
        })
    }

    /// Packs this tetrahedron into its GPU storage layout.
    #[must_use]
    pub fn to_gpu(self) -> GpuTet {
        GpuTet {
            indices: self.indices,
            dm_col0_vol: [
                self.dm_inv[0][0],
                self.dm_inv[0][1],
                self.dm_inv[0][2],
                self.rest_volume,
            ],
            dm_col1_mu: [self.dm_inv[1][0], self.dm_inv[1][1], self.dm_inv[1][2], self.mu],
            dm_col2_lambda: [
                self.dm_inv[2][0],
                self.dm_inv[2][1],
                self.dm_inv[2][2],
                self.lambda,
            ],
        }
    }
}

/// Complete static garment topology and material mesh for the learned-cloth incremental potential.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LearnedEnergyMesh {
    /// Per-vertex mass, attachment, pin, and layer metadata.
    pub vertices: Vec<LearnedVertex>,
    /// Membrane stretch triangles.
    pub triangles: Vec<LearnedTriangle>,
    /// Dihedral bending hinges.
    pub hinges: Vec<LearnedHinge>,
    /// Runtime stitch springs.
    pub stitches: Vec<LearnedStitch>,
    /// Optional volumetric Stable Neo-Hookean tetrahedra (trims/pads/buckles).
    pub tets: Vec<LearnedTet>,
}

impl LearnedEnergyMesh {
    /// Computes per-vertex masses `m_i = max((1/3) * sum_{t incident i} A_t * density_i, 1e-6)`
    /// from the mesh's rest triangle areas and writes them into `self.vertices`.
    pub fn compute_vertex_masses(&mut self, density_per_vertex: &[f32]) {
        let mut areas = vec![0.0_f64; self.vertices.len()];
        for tri in &self.triangles {
            let third = f64::from(tri.area) / 3.0;
            for &idx in &tri.indices {
                if let Some(slot) = areas.get_mut(idx as usize) {
                    *slot += third;
                }
            }
        }
        for (i, v) in self.vertices.iter_mut().enumerate() {
            let density = f64::from(
                density_per_vertex
                    .get(i)
                    .copied()
                    .unwrap_or(DEFAULT_DENSITY)
                    .max(0.0),
            );
            v.mass = ((areas[i] * density) as f32).max(MIN_VERTEX_MASS);
        }
    }

    /// Validates vertex count, index bounds, and non-negative element parameters.
    ///
    /// # Errors
    /// Returns [`LearnedEnergyError::InvalidMesh`] if the mesh is empty, exceeds
    /// [`MAX_LEARNED_VERTICES`], or contains out-of-bounds indices or invalid parameters.
    pub fn validate(&self) -> Result<(), LearnedEnergyError> {
        let n = self.vertices.len();
        if n == 0 {
            return Err(LearnedEnergyError::InvalidMesh(
                "mesh must contain at least one vertex".into(),
            ));
        }
        if n > MAX_LEARNED_VERTICES {
            return Err(LearnedEnergyError::InvalidMesh(format!(
                "vertex count {n} exceeds limit {MAX_LEARNED_VERTICES}"
            )));
        }
        for (i, v) in self.vertices.iter().enumerate() {
            if !v.mass.is_finite() || v.mass < 0.0 {
                return Err(LearnedEnergyError::InvalidMesh(format!(
                    "vertex {i} has invalid mass {}",
                    v.mass
                )));
            }
            if !v.attach.is_finite() || v.attach < 0.0 {
                return Err(LearnedEnergyError::InvalidMesh(format!(
                    "vertex {i} has invalid attach weight {}",
                    v.attach
                )));
            }
        }
        for (t, tri) in self.triangles.iter().enumerate() {
            for &idx in &tri.indices {
                if (idx as usize) >= n {
                    return Err(LearnedEnergyError::InvalidMesh(format!(
                        "triangle {t} vertex index {idx} out of range ({n})"
                    )));
                }
            }
            if !tri.area.is_finite() || tri.area <= 0.0 {
                return Err(LearnedEnergyError::InvalidMesh(format!(
                    "triangle {t} has non-positive area {}",
                    tri.area
                )));
            }
        }
        for (h, hinge) in self.hinges.iter().enumerate() {
            for &idx in &hinge.indices {
                if (idx as usize) >= n {
                    return Err(LearnedEnergyError::InvalidMesh(format!(
                        "hinge {h} vertex index {idx} out of range ({n})"
                    )));
                }
            }
            if !hinge.rest_length.is_finite() || hinge.rest_length < 0.0 {
                return Err(LearnedEnergyError::InvalidMesh(format!(
                    "hinge {h} has invalid rest_length {}",
                    hinge.rest_length
                )));
            }
        }
        for (s, stitch) in self.stitches.iter().enumerate() {
            if (stitch.u as usize) >= n || (stitch.v as usize) >= n {
                return Err(LearnedEnergyError::InvalidMesh(format!(
                    "stitch {s} indices ({}, {}) out of range ({n})",
                    stitch.u, stitch.v
                )));
            }
            if !stitch.rest_length.is_finite() || stitch.rest_length < 0.0 {
                return Err(LearnedEnergyError::InvalidMesh(format!(
                    "stitch {s} has invalid rest_length {}",
                    stitch.rest_length
                )));
            }
            if !stitch.stiffness.is_finite() || stitch.stiffness < 0.0 {
                return Err(LearnedEnergyError::InvalidMesh(format!(
                    "stitch {s} has invalid stiffness {}",
                    stitch.stiffness
                )));
            }
        }
        for (t, tet) in self.tets.iter().enumerate() {
            for &idx in &tet.indices {
                if (idx as usize) >= n {
                    return Err(LearnedEnergyError::InvalidMesh(format!(
                        "tet {t} vertex index {idx} out of range ({n})"
                    )));
                }
            }
            if !tet.rest_volume.is_finite() || tet.rest_volume <= 0.0 {
                return Err(LearnedEnergyError::InvalidMesh(format!(
                    "tet {t} has invalid rest_volume {}",
                    tet.rest_volume
                )));
            }
            if !tet.lambda.is_finite() || tet.lambda <= 0.0 || !tet.mu.is_finite() || tet.mu < 0.0 {
                return Err(LearnedEnergyError::InvalidMesh(format!(
                    "tet {t} has invalid Lamé constants (mu={}, lambda={})",
                    tet.mu, tet.lambda
                )));
            }
        }
        Ok(())
    }

    /// Packs vertex static records for GPU upload.
    #[must_use]
    pub fn gpu_vertices(&self) -> Vec<GpuVertexStatic> {
        self.vertices.iter().copied().map(LearnedVertex::to_gpu).collect()
    }

    /// Packs triangle records for GPU upload.
    #[must_use]
    pub fn gpu_triangles(&self) -> Vec<GpuTriangle> {
        self.triangles
            .iter()
            .copied()
            .map(LearnedTriangle::to_gpu)
            .collect()
    }

    /// Packs hinge records for GPU upload.
    #[must_use]
    pub fn gpu_hinges(&self) -> Vec<GpuHinge> {
        self.hinges.iter().copied().map(LearnedHinge::to_gpu).collect()
    }

    /// Packs stitch records for GPU upload.
    #[must_use]
    pub fn gpu_stitches(&self) -> Vec<GpuStitch> {
        self.stitches.iter().copied().map(LearnedStitch::to_gpu).collect()
    }

    /// Packs tetrahedron records for GPU upload.
    #[must_use]
    pub fn gpu_tets(&self) -> Vec<GpuTet> {
        self.tets.iter().copied().map(LearnedTet::to_gpu).collect()
    }
}

/// Dynamic per-vertex substep state fed to both CPU reference and GPU energy evaluators.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LearnedEnergyState {
    /// Current iterate positions `x`.
    pub positions: Vec<Vec3>,
    /// Inertial predictions `x_inertial = x_start + dt * v`.
    pub x_inertial: Vec<Vec3>,
    /// Interpolated pose targets `t_i(s)` for pinned and soft-attached vertices.
    pub targets: Vec<Vec3>,
    /// Lagged aerodynamic wind forces `f_wind` per vertex.
    pub f_wind: Vec<Vec3>,
}

impl LearnedEnergyState {
    /// Validates that every dynamic buffer matches `vertex_count`.
    ///
    /// # Errors
    /// Returns [`LearnedEnergyError::StateLengthMismatch`] on any mismatched slice length.
    pub fn validate_len(&self, vertex_count: usize) -> Result<(), LearnedEnergyError> {
        for (field, actual) in [
            ("positions", self.positions.len()),
            ("x_inertial", self.x_inertial.len()),
            ("targets", self.targets.len()),
            ("f_wind", self.f_wind.len()),
        ] {
            if actual != vertex_count {
                return Err(LearnedEnergyError::StateLengthMismatch {
                    field,
                    expected: vertex_count,
                    actual,
                });
            }
        }
        Ok(())
    }

    /// Packs vertex positions into `[x, y, z, 0.0]` `vec4<f32>` elements for GPU upload.
    #[must_use]
    pub fn gpu_positions(&self) -> Vec<[f32; 4]> {
        self.positions.iter().map(|p| [p.x, p.y, p.z, 0.0]).collect()
    }

    /// Packs vertex kinematics (`x_inertial`, `targets`, `f_wind`) for GPU upload.
    #[must_use]
    pub fn gpu_kinematics(&self) -> Vec<GpuVertexKinematics> {
        self.x_inertial
            .iter()
            .zip(&self.targets)
            .zip(&self.f_wind)
            .map(|((xi, t), w)| GpuVertexKinematics {
                x_inertial: [xi.x, xi.y, xi.z, 0.0],
                pose_target: [t.x, t.y, t.z, 0.0],
                f_wind: [w.x, w.y, w.z, 0.0],
            })
            .collect()
    }
}

/// Scalar substep parameters for incremental-potential evaluation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LearnedEnergyParams {
    /// Substep size `dt` in seconds (`> 0`).
    pub dt: f32,
    /// Gravity vector in m/s².
    pub gravity: Vec3,
    /// Soft pose-attachment stiffness in N/m (`>= 0`).
    pub attach_stiffness: f32,
    /// Multiplier applied to nodal `f_wind` forces.
    pub wind_scale: f32,
}

impl Default for LearnedEnergyParams {
    fn default() -> Self {
        Self {
            dt: DEFAULT_DT,
            gravity: Vec3::from_array(DEFAULT_GRAVITY),
            attach_stiffness: DEFAULT_ATTACH_STIFFNESS,
            wind_scale: 1.0,
        }
    }
}

impl LearnedEnergyParams {
    /// Validates scalar parameters and packs the GPU uniform block for `mesh`.
    ///
    /// # Errors
    /// Returns [`LearnedEnergyError::InvalidMesh`] if `dt <= 0` or any scalar parameter is non-finite.
    pub fn to_gpu(&self, mesh: &LearnedEnergyMesh) -> Result<GpuEnergyParams, LearnedEnergyError> {
        if !self.dt.is_finite() || self.dt <= 0.0 {
            return Err(LearnedEnergyError::InvalidMesh(format!(
                "dt must be finite and positive, got {}",
                self.dt
            )));
        }
        if !self.gravity.is_finite() || !self.attach_stiffness.is_finite() || !self.wind_scale.is_finite() {
            return Err(LearnedEnergyError::InvalidMesh(
                "energy scalar parameters must be finite".into(),
            ));
        }
        let inv_dt_sq = (1.0_f64 / (f64::from(self.dt) * f64::from(self.dt))) as f32;
        Ok(GpuEnergyParams {
            counts0: [
                mesh.vertices.len() as u32,
                mesh.triangles.len() as u32,
                mesh.hinges.len() as u32,
                mesh.stitches.len() as u32,
            ],
            counts1: [mesh.tets.len() as u32, 0, 0, 0],
            gravity_inv_dt_sq: [self.gravity.x, self.gravity.y, self.gravity.z, inv_dt_sq],
            scalar_params: [self.attach_stiffness, self.dt, self.wind_scale, 0.0],
        })
    }
}

/// Per-term energy breakdown from the CPU `f64` reference evaluator.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct EnergyBreakdown {
    /// Inertial potential `E_inertia`.
    pub inertia: f64,
    /// Gravitational potential `E_gravity`.
    pub gravity: f64,
    /// Lagged aerodynamic wind potential `E_wind`.
    pub wind: f64,
    /// Membrane stretch energy `E_stretch`.
    pub stretch: f64,
    /// Dihedral bending energy `E_bend`.
    pub bend: f64,
    /// Stitch spring energy `E_stitch`.
    pub stitch: f64,
    /// Soft pose-attachment energy `E_attach`.
    pub attach: f64,
    /// Volumetric Stable Neo-Hookean tetrahedral energy `E_tet`.
    pub tet: f64,
}

impl EnergyBreakdown {
    /// Total incremental potential across all evaluated energy terms.
    #[must_use]
    pub fn total(&self) -> f64 {
        self.inertia
            + self.gravity
            + self.wind
            + self.stretch
            + self.bend
            + self.stitch
            + self.attach
            + self.tet
    }
}

/// Full output of the CPU `f64` reference incremental-potential evaluator.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EnergyEvaluation {
    /// Per-term energy totals.
    pub breakdown: EnergyBreakdown,
    /// Per-vertex `f64` energy gradients (pinned vertices zeroed when masked).
    pub gradients: Vec<DVec3>,
}

/// Returns `true` when `v` is `NaN`, `+Inf`, or `-Inf`, matching the core-WGSL exponent-bit check
/// `(bitcast<u32>(v) & 0x7F800000u) == 0x7F800000u`.
#[must_use]
pub fn is_non_finite_f32(v: f32) -> bool {
    (v.to_bits() & 0x7F80_0000) == 0x7F80_0000
}

/// Encodes a finite `f32` into signed two's-complement 64-bit `Q31.32` words `(lo, hi)` using the
/// exact split-16 algorithm executed by the WGSL compute shaders.
///
/// Returns `(lo, hi, flags)` where `flags` has [`FLAG_NON_FINITE`] set (and `(0, 0)`) if `v` is
/// non-finite, or [`FLAG_ACCUM_CLAMPED`] if `|v| > Q31_32_CLAMP_MAX`.
#[must_use]
pub fn encode_q31_32(v: f32) -> (u32, u32, u32) {
    if is_non_finite_f32(v) {
        return (0, 0, FLAG_NON_FINITE);
    }
    let abs_v = v.abs();
    let clamped_flag = if abs_v > Q31_32_CLAMP_MAX {
        FLAG_ACCUM_CLAMPED
    } else {
        0
    };
    let ax = abs_v.min(Q31_32_CLAMP_MAX);
    let whole = ax.floor();
    let frac = ax - whole;
    let scaled = frac * 65_536.0;
    let f_hi = scaled.floor();
    let f_lo = ((scaled - f_hi) * 65_536.0).round();
    let f_hi_u = f_hi as u32;
    let f_lo_u = f_lo as u32;
    let carry_mid = f_lo_u >> 16;
    let f_lo_masked = f_lo_u & 0xFFFF;
    let f_hi_total = f_hi_u + carry_mid;
    let carry_hi = f_hi_total >> 16;
    let lo_u = ((f_hi_total & 0xFFFF) << 16) | f_lo_masked;
    let hi_u = (whole as u32).wrapping_add(carry_hi);
    if v < 0.0 {
        let neg_lo = (!lo_u).wrapping_add(1);
        let neg_hi = (!hi_u).wrapping_add(u32::from(neg_lo == 0));
        (neg_lo, neg_hi, clamped_flag)
    } else {
        (lo_u, hi_u, clamped_flag)
    }
}

/// Carry-propagating two-word unsigned addition matching the WGSL `atomicAdd` reduction.
#[must_use]
pub fn add_q31_32_words(acc: (u32, u32), val: (u32, u32)) -> (u32, u32) {
    let (old_lo, old_hi) = acc;
    let (val_lo, val_hi) = val;
    let new_lo = old_lo.wrapping_add(val_lo);
    let carry = u32::from(new_lo < old_lo);
    let new_hi = old_hi.wrapping_add(val_hi).wrapping_add(carry);
    (new_lo, new_hi)
}

/// Decodes a signed two's-complement 64-bit `Q31.32` accumulator `(lo, hi)` back to `f32`,
/// matching `energy-resolve.wgsl`.
#[must_use]
pub fn decode_q31_32(lo: u32, hi: u32) -> f32 {
    let is_neg = (hi >> 31) != 0;
    let (m_lo, m_hi) = if is_neg {
        let neg_lo = (!lo).wrapping_add(1);
        let neg_hi = (!hi).wrapping_add(u32::from(neg_lo == 0));
        (neg_lo, neg_hi)
    } else {
        (lo, hi)
    };
    let mag = (m_hi as f32)
        + ((m_lo >> 16) as f32) * 1.525_878_9e-5_f32
        + ((m_lo & 0xFFFF) as f32) * 2.328_306_4e-10_f32;
    if is_neg { -mag } else { mag }
}
