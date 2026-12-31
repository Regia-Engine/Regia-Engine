// SPDX-License-Identifier: MPL-2.0
//! Tier-1 GPU narrowphase, Luby/Jones-Plassmann contact graph coloring, and XPBD colored
//! Gauss-Seidel + Jacobi-overflow solver (`docs/specs/146-gpu-physics.md` § 2, § 4 items 3–4, § 5;
//! ADR-15690, ADR-15786).
//!
//! # XPBD contact operation order (spec 146 § 2)
//!
//! Both [`oracle::solve_contact_point_xpbd`] and the WGSL solvers (`solve_color.wgsl`,
//! `solve_jacobi.wgsl`) evaluate each unilateral contact point `j` with normal `n` (pointing from
//! body A to body B), compliance `alpha`, substep duration `h = dt / substeps`, accumulated
//! multiplier `lambda`, lever arms `r_a = p - x_a` and `r_b = p - x_b`, and body-frame angular
//! Jacobians `tau_a = quat_inv_rotate(q_a, cross(r_a, n))` and
//! `tau_b = quat_inv_rotate(q_b, cross(r_b, n))` in the exact `f32` operation order:
//!
//! 1. `alpha_tilde = alpha / (h * h)`. Hard contact: `alpha = 0.0`.
//! 2. `w = inv_m_a + dot(tau_a, inv_i_a * tau_a) + inv_m_b + dot(tau_b, inv_i_b * tau_b)`.
//!    (Equivalently `w = grad_C . (M^-1 grad_C)` with body-frame diagonal inverse inertia.)
//! 3. `v_n = dot(n, v_b - v_a) + dot(tau_b, w_b) - dot(tau_a, w_a)`, `C = bias + v_n`,
//!    `delta_lambda = (-C - alpha_tilde * lambda) / (w + alpha_tilde)`.
//! 4. Unilateral clamp: if `lambda + delta_lambda < 0.0`, set `delta_lambda = -lambda` so
//!    `lambda` stays `>= 0.0`.
//! 5. `lambda = lambda + delta_lambda`, then `delta_v = M^-1 grad_C * delta_lambda` on the two
//!    bodies:
//!    - `v_a -= (inv_m_a * delta_lambda) * n`, `w_a -= (inv_i_a * tau_a) * delta_lambda`
//!    - `v_b += (inv_m_b * delta_lambda) * n`, `w_b += (inv_i_b * tau_b) * delta_lambda`
//!
//! Static contacts have `inv_m_b = 0` and `inv_i_b = 0`. Kinematic obstacles have `inv_m = 0` and
//! `inv_i = 0`, receive no velocity update on the GPU, and record the equal-and-opposite impulse
//! in [`GpuImpulseRecord`] for one-frame-late CPU coupling.
//!
//! Within any color class `0..max_gs_colors`, no two manifolds share a dynamic body; color `k`
//! reads the velocities color `k - 1` wrote. Residual manifolds past `max_gs_colors` evaluate the
//! exact same XPBD formula, then the same post-normal Coulomb friction, in a Jacobi pass and
//! average those deltas on each dynamic body.

#[cfg(feature = "experimental_gpu_physics")]
pub mod gpu;
pub mod oracle;

use regia_phys_core::linalg::Vec3;
use regia_phys_core::{BodyId, BodyType, Shape, World};

use crate::broadphase::static_bvh::StaticBvhHostData;
use crate::broadphase::{BroadphaseFlags, STATIC_PROXY_BODY, STATIC_PROXY_TRIANGLE};
use crate::error::GpuPhysicsError;
use crate::layout::INVALID_GPU_SLOT;

/// Byte stride of [`GpuContactManifold`].
pub const CONTACT_MANIFOLD_STRIDE: usize = 128;
/// Maximum contact points stored per [`GpuContactManifold`].
pub const MAX_MANIFOLD_POINTS: usize = 4;
/// Byte stride of [`GpuImpulseRecord`].
pub const IMPULSE_RECORD_STRIDE: usize = 48;
/// Byte stride of [`GpuStaticPrim`].
pub const STATIC_PRIM_STRIDE: usize = 48;

/// Manifold flag bit 0: body B is a static BVH primitive (`body_b == INVALID_GPU_SLOT`).
pub const MANIFOLD_FLAG_STATIC_B: u32 = 1 << 0;
/// Manifold flag bit 1: body B is a GPU kinematic slot (`inv_mass == 0`).
pub const MANIFOLD_FLAG_KINEMATIC_B: u32 = 1 << 1;
/// Manifold flag bit 2: body A is a GPU kinematic slot (`inv_mass == 0`).
pub const MANIFOLD_FLAG_KINEMATIC_A: u32 = 1 << 2;
/// Bit shift in [`GpuContactManifold::flags`] where the 8-bit assigned color index begins.
pub const MANIFOLD_COLOR_SHIFT: u32 = 8;
/// Bit mask for the 8-bit color index in [`GpuContactManifold::flags`].
pub const MANIFOLD_COLOR_MASK: u32 = 0xff;
/// Sentinel color byte indicating a manifold has not yet been assigned a Gauss-Seidel color.
pub const MANIFOLD_UNCOLORED: u32 = 0xff;
/// Bit shift in [`GpuContactManifold::flags`] where the 16-bit recovery speed (mm/s) begins.
pub const MANIFOLD_RECOVERY_SPEED_SHIFT: u32 = 16;

/// Overlap with a kinematic body, in meters, that earns no recovery speed.
pub const KINEMATIC_RECOVERY_SLOP_M: f32 = 0.02;
/// Recovery speed gained per meter of overlap beyond the slop, in 1/s.
pub const KINEMATIC_RECOVERY_RATE: f32 = 10.0;
/// Upper bound of the recovery speed in m/s (a rise of about 13 mm under Earth gravity).
pub const KINEMATIC_RECOVERY_MAX_SPEED: f32 = 0.5;

/// Static primitive kind code for a world-space triangle.
pub const STATIC_PRIM_TRIANGLE: u32 = 0;
/// Static primitive kind code for a world-space oriented box.
pub const STATIC_PRIM_BOX: u32 = 1;
/// Static primitive kind code for a world-space half-space plane (`dot(normal, p) <= offset`).
pub const STATIC_PRIM_HALF_SPACE: u32 = 2;
/// Static primitive kind code for a world-space sphere.
pub const STATIC_PRIM_SPHERE: u32 = 3;
/// Static primitive kind code for a world-space capsule.
pub const STATIC_PRIM_CAPSULE: u32 = 4;

/// Maximum Gauss-Seidel color classes supported by the GPU coloring and solver pipelines.
pub const MAX_SUPPORTED_GS_COLORS: u32 = 32;

/// Default XPBD colored Gauss-Seidel iterations per substep (shared by acceptance test 3 and
/// the 100,000-body speed-bar benchmark).
pub const DEFAULT_SOLVER_ITERATIONS: u32 = 8;

/// Default Coulomb friction coefficient applied to contact manifolds (`0.0` disables friction).
pub const DEFAULT_CONTACT_FRICTION: f32 = 0.5;

/// Maximum permitted `f32` ULP distance between slot-swapped two-sphere gap results or between
/// a single-contact GPU XPBD readback and the scalar CPU oracle (allows hardware FMA contraction).
pub const MAX_SOLVE_ULP: u32 = 8;

/// Documented vertical position band (in meters) around the rest height for the 10-box column
/// stability acceptance test (`|top_y - rest_y| <= STACK_HEIGHT_BAND_M`).
pub const STACK_HEIGHT_BAND_M: f32 = 0.15;

/// 128-byte contact manifold produced by narrowphase and consumed by coloring and XPBD solve.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct GpuContactManifold {
    /// Dynamic or kinematic GPU slot index for body A.
    pub body_a: u32,
    /// Dynamic or kinematic GPU slot index for body B, or [`INVALID_GPU_SLOT`] for static.
    pub body_b: u32,
    /// Number of valid contact points in `0..=4`.
    pub point_count: u32,
    /// Low byte: `MANIFOLD_FLAG_*`; bits `8..16`: assigned color index (`MANIFOLD_UNCOLORED` = `0xff`);
    /// bits `16..32`: recovery speed out of a kinematic overlap in mm/s (integrated substeps only).
    pub flags: u32,
    /// `[nx, ny, nz, compliance]`, where `(nx, ny, nz)` is the unit normal from A to B.
    pub normal_compliance: [f32; 4],
    /// Up to four world-space contact points `[px, py, pz, penetration]`.
    pub points: [[f32; 4]; MAX_MANIFOLD_POINTS],
    /// Accumulated XPBD normal multipliers `lambda` (`>= 0.0`) for points `0..4`.
    pub lambdas: [f32; 4],
    /// Precomputed XPBD velocity-space contact biases for points `0..4`.
    pub biases: [f32; 4],
}

impl GpuContactManifold {
    /// Construct an uncolored dynamic-dynamic or dynamic-kinematic manifold with `points`.
    #[must_use]
    pub fn new(
        body_a: u32,
        body_b: u32,
        flags: u32,
        normal: [f32; 3],
        compliance: f32,
        points: &[([f32; 3], f32)],
    ) -> Self {
        let count = points.len().min(MAX_MANIFOLD_POINTS);
        let mut pts = [[0.0_f32; 4]; MAX_MANIFOLD_POINTS];
        for (dst, &(p, pen)) in pts.iter_mut().zip(points.iter().take(count)) {
            *dst = [p[0], p[1], p[2], pen];
        }
        Self {
            body_a,
            body_b,
            point_count: count as u32,
            flags: (flags & 0xff) | (MANIFOLD_UNCOLORED << MANIFOLD_COLOR_SHIFT),
            normal_compliance: [normal[0], normal[1], normal[2], compliance],
            points: pts,
            lambdas: [0.0; 4],
            biases: [0.0; 4],
        }
    }

    /// Assigned Gauss-Seidel color index, or `None` if uncolored / overflowed to Jacobi.
    #[must_use]
    pub const fn assigned_color(self) -> Option<u32> {
        let c = (self.flags >> MANIFOLD_COLOR_SHIFT) & MANIFOLD_COLOR_MASK;
        if c == MANIFOLD_UNCOLORED { None } else { Some(c) }
    }

    /// True when body B is a static BVH primitive.
    #[must_use]
    pub const fn is_static_b(self) -> bool {
        (self.flags & MANIFOLD_FLAG_STATIC_B) != 0 || self.body_b == INVALID_GPU_SLOT
    }

    /// True when body A is dynamic (participates in coloring and velocity updates).
    #[must_use]
    pub const fn is_dynamic_a(self) -> bool {
        (self.flags & MANIFOLD_FLAG_KINEMATIC_A) == 0
    }

    /// True when body B is dynamic (participates in coloring and velocity updates).
    #[must_use]
    pub const fn is_dynamic_b(self) -> bool {
        !self.is_static_b() && (self.flags & MANIFOLD_FLAG_KINEMATIC_B) == 0
    }
}

/// 48-byte impulse record emitted when a GPU dynamic body collides with a kinematic obstacle
/// (spec 146 § 5).
///
/// The CPU coupling stage reads this buffer one frame later and applies `impulse` at `point` to
/// `(cpu_body, generation)` on `Mode::Fast` worlds (never on lockstep worlds).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct GpuImpulseRecord {
    /// Equal-and-opposite impulse `[jx, jy, jz, 0.0]` in N*s acting on the kinematic body.
    pub impulse: [f32; 4],
    /// World-space contact application point `[px, py, pz, 0.0]`.
    pub point: [f32; 4],
    /// Core `BodyId` slot index of the kinematic obstacle.
    pub cpu_body: u32,
    /// Generation counter of the kinematic obstacle at tag time.
    pub generation: u32,
    /// Low 32 bits of the producing simulation frame number.
    pub frame_lo: u32,
    /// High 32 bits of the producing simulation frame number.
    pub frame_hi: u32,
}

impl GpuImpulseRecord {
    /// Reconstruct the 64-bit producing frame counter from `(frame_lo, frame_hi)`.
    #[must_use]
    pub const fn frame(self) -> u64 {
        (self.frame_lo as u64) | ((self.frame_hi as u64) << 32)
    }
}

/// 48-byte per-proxy world-space static primitive record consumed by static narrowphase.
///
/// Indexed 1-to-1 with [`StaticBvhHostData::proxies`], allowing O(1) narrowphase lookup for
/// static triangles, boxes, half-spaces, spheres, and capsules.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct GpuStaticPrim {
    /// Primary vector `[x, y, z, f32::from_bits(prim_kind)]`.
    pub p0: [f32; 4],
    /// Secondary vector (triangle `v1`, box orientation quat, plane `[offset, 0, 0, 0]`, sphere `[radius, 0, 0, 0]`, capsule `[p1.xyz, radius]`).
    pub p1: [f32; 4],
    /// Tertiary vector (triangle `v2`, box `[hx, hy, hz, 0.0]`).
    pub p2: [f32; 4],
}

impl GpuStaticPrim {
    /// Encode a world-space triangle primitive.
    #[must_use]
    pub fn triangle(v0: [f32; 3], v1: [f32; 3], v2: [f32; 3]) -> Self {
        Self {
            p0: [v0[0], v0[1], v0[2], f32::from_bits(STATIC_PRIM_TRIANGLE)],
            p1: [v1[0], v1[1], v1[2], 0.0],
            p2: [v2[0], v2[1], v2[2], 0.0],
        }
    }

    /// Encode a world-space oriented box primitive.
    #[must_use]
    pub fn oriented_box(center: [f32; 3], orientation: [f32; 4], half: [f32; 3]) -> Self {
        Self {
            p0: [center[0], center[1], center[2], f32::from_bits(STATIC_PRIM_BOX)],
            p1: orientation,
            p2: [half[0], half[1], half[2], 0.0],
        }
    }

    /// Encode a world-space half-space plane (`dot(normal, p) <= offset`, unit outward `normal`).
    #[must_use]
    pub fn half_space(normal: [f32; 3], offset: f32) -> Self {
        Self {
            p0: [
                normal[0],
                normal[1],
                normal[2],
                f32::from_bits(STATIC_PRIM_HALF_SPACE),
            ],
            p1: [offset, 0.0, 0.0, 0.0],
            p2: [0.0; 4],
        }
    }

    /// Encode a world-space sphere primitive.
    #[must_use]
    pub fn sphere(center: [f32; 3], radius: f32) -> Self {
        Self {
            p0: [
                center[0],
                center[1],
                center[2],
                f32::from_bits(STATIC_PRIM_SPHERE),
            ],
            p1: [radius, 0.0, 0.0, 0.0],
            p2: [0.0; 4],
        }
    }

    /// Encode a world-space capsule primitive from segment endpoints and radius.
    #[must_use]
    pub fn capsule(a: [f32; 3], b: [f32; 3], radius: f32) -> Self {
        Self {
            p0: [a[0], a[1], a[2], f32::from_bits(STATIC_PRIM_CAPSULE)],
            p1: [b[0], b[1], b[2], radius],
            p2: [0.0; 4],
        }
    }

    /// Primitive kind code (`STATIC_PRIM_*`).
    #[must_use]
    pub fn kind(self) -> u32 {
        self.p0[3].to_bits()
    }
}

const _: () = {
    assert!(core::mem::size_of::<GpuContactManifold>() == CONTACT_MANIFOLD_STRIDE);
    assert!(core::mem::size_of::<GpuImpulseRecord>() == IMPULSE_RECORD_STRIDE);
    assert!(core::mem::size_of::<GpuStaticPrim>() == STATIC_PRIM_STRIDE);
};

/// Build per-proxy [`GpuStaticPrim`] records aligned 1-to-1 with `static_bvh.proxies`.
///
/// When `world` is provided, solid static bodies (`STATIC_PROXY_BODY`) resolve their exact
/// world-space half-space, sphere, capsule, or oriented box geometry; otherwise they fall back
/// to the axis-aligned box spanning `[proxy.min, proxy.max]`.
#[must_use]
pub fn build_static_primitives(static_bvh: &StaticBvhHostData, world: Option<&World>) -> Vec<GpuStaticPrim> {
    let mut prims = vec![GpuStaticPrim::default(); static_bvh.proxies.len()];
    let mut tri_assigned = vec![false; static_bvh.proxies.len()];

    for tri in &static_bvh.triangles {
        let proxy_idx = tri.v0[3].to_bits() as usize;
        if let Some(slot) = prims.get_mut(proxy_idx) {
            *slot = GpuStaticPrim::triangle(
                [tri.v0[0], tri.v0[1], tri.v0[2]],
                [tri.v1[0], tri.v1[1], tri.v1[2]],
                [tri.v2[0], tri.v2[1], tri.v2[2]],
            );
            tri_assigned[proxy_idx] = true;
        }
    }

    for (idx, proxy) in static_bvh.proxies.iter().enumerate() {
        if proxy.proxy_kind == STATIC_PROXY_TRIANGLE && tri_assigned[idx] {
            continue;
        }
        if proxy.proxy_kind == STATIC_PROXY_BODY
            && let Some(w) = world
            && let Some(prim) = resolve_world_static_body(w, proxy.body_id, proxy.body_generation)
        {
            prims[idx] = prim;
            continue;
        }
        let center = [
            0.5 * (proxy.min[0] + proxy.max[0]),
            0.5 * (proxy.min[1] + proxy.max[1]),
            0.5 * (proxy.min[2] + proxy.max[2]),
        ];
        let half = [
            0.5 * (proxy.max[0] - proxy.min[0]),
            0.5 * (proxy.max[1] - proxy.min[1]),
            0.5 * (proxy.max[2] - proxy.min[2]),
        ];
        prims[idx] = GpuStaticPrim::oriented_box(center, [0.0, 0.0, 0.0, 1.0], half);
    }
    prims
}

fn resolve_world_static_body(world: &World, body_id: u32, generation: u32) -> Option<GpuStaticPrim> {
    let id = BodyId::from_index(body_id);
    if world.body_generation(id) != Some(generation) || world.body_type(id) != BodyType::Static {
        return None;
    }
    let xf = world.transform(id);
    match world.body_shape(id) {
        Shape::HalfSpace(plane) => {
            let n_w = xf.q.rotate(plane.normal);
            let len = (n_w.x * n_w.x + n_w.y * n_w.y + n_w.z * n_w.z).sqrt();
            if len <= 1e-7 {
                return None;
            }
            let n = Vec3::new(n_w.x / len, n_w.y / len, n_w.z / len);
            let point_on_plane = xf.apply(plane.normal.scale(plane.offset));
            let offset = n.dot(point_on_plane);
            Some(GpuStaticPrim::half_space(n.to_array(), offset))
        }
        Shape::Sphere(s) => {
            let c = xf.apply(s.center);
            Some(GpuStaticPrim::sphere(c.to_array(), s.radius))
        }
        Shape::Capsule(c) => {
            let p0 = xf.apply(c.center1);
            let p1 = xf.apply(c.center2);
            Some(GpuStaticPrim::capsule(p0.to_array(), p1.to_array(), c.radius))
        }
        Shape::Hull(hull) => {
            let mid = (hull.aabb.lower + hull.aabb.upper).scale(0.5);
            let half = (hull.aabb.upper - hull.aabb.lower).scale(0.5);
            let world_center = xf.apply(mid);
            Some(GpuStaticPrim::oriented_box(
                world_center.to_array(),
                [xf.q.v.x, xf.q.v.y, xf.q.v.z, xf.q.s],
                half.to_array(),
            ))
        }
        Shape::Mesh(_) | Shape::HeightField(_) | Shape::Compound(_) => None,
    }
}

/// Configuration for narrowphase, contact graph coloring, and XPBD contact solving.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SolverConfig {
    /// XPBD colored Gauss-Seidel iterations per substep.
    pub iterations: u32,
    /// Maximum Gauss-Seidel colors before residual contacts run in Jacobi mode (`32` discrete, `8` mobile).
    pub max_gs_colors: u32,
    /// XPBD contact compliance `alpha` (`0.0` for hard rigid contact).
    pub compliance: f32,
    /// Coulomb friction coefficient (`0.0` disables tangent friction).
    pub friction: f32,
    /// Optional explicit contact manifold buffer capacity override.
    pub max_manifolds_override: Option<u32>,
    /// Optional explicit kinematic impulse record buffer capacity override.
    pub max_impulses_override: Option<u32>,
}

impl Default for SolverConfig {
    fn default() -> Self {
        Self {
            iterations: DEFAULT_SOLVER_ITERATIONS,
            max_gs_colors: MAX_SUPPORTED_GS_COLORS,
            compliance: 0.0,
            friction: DEFAULT_CONTACT_FRICTION,
            max_manifolds_override: None,
            max_impulses_override: None,
        }
    }
}

impl SolverConfig {
    /// Validate solver configuration fields before dispatch.
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::BadParams`] if `max_gs_colors > MAX_SUPPORTED_GS_COLORS`,
    /// `compliance` is negative/non-finite, or `friction` is negative/non-finite.
    pub fn validate(self) -> Result<(), GpuPhysicsError> {
        if self.max_gs_colors > MAX_SUPPORTED_GS_COLORS
            || !self.compliance.is_finite()
            || self.compliance < 0.0
            || !self.friction.is_finite()
            || self.friction < 0.0
        {
            return Err(GpuPhysicsError::BadParams);
        }
        Ok(())
    }

    /// Effective manifold buffer capacity for `max_pairs` dynamic and `max_static_pairs` static pairs.
    #[must_use]
    pub fn effective_max_manifolds(self, max_pairs: u32, max_static_pairs: u32) -> u32 {
        self.max_manifolds_override
            .unwrap_or_else(|| max_pairs.saturating_add(max_static_pairs).max(64))
            .max(1)
    }

    /// Effective kinematic impulse record capacity for `active_bodies`.
    #[must_use]
    pub fn effective_max_impulses(self, active_bodies: u32) -> u32 {
        self.max_impulses_override
            .unwrap_or_else(|| active_bodies.saturating_mul(4).max(64))
            .max(1)
    }
}

/// Clock source for [`NarrowSolveStageTimes`] and [`FullFrameTimes`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SolverTimingSource {
    /// Hardware or ICD GPU compute-pass timestamp queries.
    GpuTimestamp,
    /// Host wall clock around submit + poll when timestamp queries are unsupported.
    CpuElapsed,
}

/// Per-stage milliseconds for narrowphase, coloring, and XPBD solve (readback excluded).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NarrowSolveStageTimes {
    /// Narrowphase manifold generation pass time in milliseconds.
    pub narrowphase_ms: f32,
    /// Contact graph coloring and bucket scatter pass time in milliseconds.
    pub color_ms: f32,
    /// XPBD colored Gauss-Seidel, Jacobi overflow, pose update, and force-clear pass time in milliseconds.
    pub solve_ms: f32,
    /// Clock that produced these timings.
    pub source: SolverTimingSource,
}

impl NarrowSolveStageTimes {
    /// Zeroed timing record.
    #[must_use]
    pub const fn zero(source: SolverTimingSource) -> Self {
        Self {
            narrowphase_ms: 0.0,
            color_ms: 0.0,
            solve_ms: 0.0,
            source,
        }
    }

    /// Sum of narrowphase, coloring, and solve times in milliseconds.
    #[must_use]
    pub fn total_ms(self) -> f32 {
        self.narrowphase_ms + self.color_ms + self.solve_ms
    }
}

/// Full tier-1 frame timings summed across all substeps plus one sleep pass (readback excluded).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FullFrameTimes {
    /// Total integrate pass time across all substeps in milliseconds.
    pub integrate_ms: f32,
    /// Total broadphase time across all substeps in milliseconds.
    pub broadphase_ms: f32,
    /// Total narrowphase time across all substeps in milliseconds.
    pub narrowphase_ms: f32,
    /// Total contact graph coloring time across all substeps in milliseconds.
    pub color_ms: f32,
    /// Total XPBD solve + pose update + force clear time across all substeps in milliseconds.
    pub solve_ms: f32,
    /// Sleep pass time (once after the last substep) in milliseconds.
    pub sleep_ms: f32,
    /// Clock that produced these timings.
    pub source: SolverTimingSource,
}

impl FullFrameTimes {
    /// Zeroed full-frame timing record.
    #[must_use]
    pub const fn zero(source: SolverTimingSource) -> Self {
        Self {
            integrate_ms: 0.0,
            broadphase_ms: 0.0,
            narrowphase_ms: 0.0,
            color_ms: 0.0,
            solve_ms: 0.0,
            sleep_ms: 0.0,
            source,
        }
    }

    /// Sum of narrowphase, coloring, and XPBD solve across all substeps.
    #[must_use]
    pub fn narrow_and_solve_ms(self) -> f32 {
        self.narrowphase_ms + self.color_ms + self.solve_ms
    }

    /// Sum of integrate (all substeps) and sleep (once) in milliseconds.
    #[must_use]
    pub fn integrate_and_sleep_ms(self) -> f32 {
        self.integrate_ms + self.sleep_ms
    }

    /// Full tier-1 frame sum in milliseconds (`integrate + broadphase + narrowphase + color + solve + sleep`).
    #[must_use]
    pub fn total_ms(self) -> f32 {
        self.integrate_ms
            + self.broadphase_ms
            + self.narrowphase_ms
            + self.color_ms
            + self.solve_ms
            + self.sleep_ms
    }
}

/// Diagnostic readback of narrowphase manifolds, coloring buckets, and kinematic impulse records.
///
/// Readback is strictly for tests and post-timing verification, never on the timed frame path.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NarrowSolveReadback {
    /// Broadphase flags observed by narrowphase; when non-zero, narrowphase and solver did not run.
    pub broadphase_flags: BroadphaseFlags,
    /// Raw number of manifolds emitted by narrowphase (before capacity clamping).
    pub raw_manifold_count: u32,
    /// Active contact manifolds read back from the GPU.
    pub manifolds: Vec<GpuContactManifold>,
    /// Number of Gauss-Seidel colors used (`0..=max_gs_colors`).
    pub colors_used: u32,
    /// Number of residual manifolds that exceeded `max_gs_colors` and ran on the Jacobi path.
    pub jacobi_contact_count: u32,
    /// Per-bucket counts (`color_counts[0..max_gs_colors]` for GS colors, `color_counts[max_gs_colors]` for Jacobi).
    pub color_counts: Vec<u32>,
    /// Compacted manifold index list ordered by bucket (`0..=max_gs_colors`).
    pub colored_indices: Vec<u32>,
    /// Kinematic impulse records emitted for dynamic-against-kinematic contacts.
    pub impulses: Vec<GpuImpulseRecord>,
    /// True if manifold output exceeded the allocated manifold buffer capacity.
    pub manifold_overflow: bool,
    /// True if kinematic impulse output exceeded the allocated impulse buffer capacity.
    pub impulse_overflow: bool,
    /// Dynamics buffer readback (forces and torques) to verify end-of-solve clearing.
    pub dynamics_forces: Vec<[f32; 3]>,
    /// Dynamics buffer torques read back to verify end-of-solve clearing.
    pub dynamics_torques: Vec<[f32; 3]>,
}

/// Optional input for direct GPU solver dispatch (used by unit and acceptance tests to exercise
/// hand-built contact graphs, custom color buckets, and unilateral/Jacobi/inertia checks).
#[derive(Clone, Debug)]
pub struct DirectSolveInput<'a> {
    /// Hand-built contact manifolds to upload and solve.
    pub manifolds: &'a [GpuContactManifold],
    /// Optional explicit color buckets (each inner slice lists manifold indices dispatched in that
    /// color; when `None`, GPU Luby coloring runs automatically).
    pub explicit_colors: Option<&'a [Vec<u32>]>,
    /// Optional explicit Jacobi overflow bucket (manifold indices; only used when `explicit_colors` is `Some`).
    pub explicit_jacobi: Option<&'a [u32]>,
    /// Substep duration `h` in seconds.
    pub h: f32,
    /// True when `positions` already include `h * v_pred` (from `integrate`); false when solving
    /// directly from pre-integrate poses.
    pub post_integrate: bool,
    /// Whether to clear `dynamics` force and torque buffers at the end of the solve.
    pub clear_forces: bool,
    /// Producing simulation frame number stamped onto emitted [`GpuImpulseRecord`]s.
    pub frame: u64,
    /// Solver iteration, color-cap, compliance, and friction settings.
    pub config: SolverConfig,
}
