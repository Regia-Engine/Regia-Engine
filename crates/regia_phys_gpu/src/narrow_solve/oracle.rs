// SPDX-License-Identifier: MPL-2.0
//! Feature-independent CPU oracle matching the documented `f32` operation order of the GPU
//! narrowphase, Luby/Jones-Plassmann contact graph coloring, and XPBD colored Gauss-Seidel /
//! Jacobi-overflow solver (`docs/specs/146-gpu-physics.md` § 2, § 4 items 3–4, ADR-15690, ADR-15786).
//!
//! # XPBD contact operation order (spec 146 § 2)
//!
//! For one unilateral contact point with normal `n` (pointing from body A to body B), compliance
//! `alpha` (`0.0` for hard contact), substep duration `h`, precomputed velocity-space bias `bias`,
//! and accumulated normal multiplier `lambda`:
//!
//! 1. `alpha_tilde = alpha / (h * h)`.
//! 2. `w = inv_m_a + dot(tau_a, inv_i_a * tau_a) + inv_m_b + dot(tau_b, inv_i_b * tau_b)`
//!    where `tau_a = quat_inv_rotate(q_a, cross(p - x_a, n))` and
//!    `tau_b = quat_inv_rotate(q_b, cross(p - x_b, n))`.
//! 3. `v_n = dot(n, v_b - v_a) + dot(tau_b, w_b) - dot(tau_a, w_a)`,
//!    `c_val = bias + v_n`,
//!    `delta_lambda = (-c_val - alpha_tilde * lambda) / (w + alpha_tilde)`.
//! 4. Unilateral clamp: if `lambda + delta_lambda < 0.0`, set `delta_lambda = -lambda`.
//! 5. `lambda = lambda + delta_lambda`, then:
//!    - `v_a -= (inv_m_a * delta_lambda) * n`, `w_a -= (inv_i_a * tau_a) * delta_lambda`
//!    - `v_b += (inv_m_b * delta_lambda) * n`, `w_b += (inv_i_b * tau_b) * delta_lambda`

use crate::layout::{
    BODY_TYPE_DYNAMIC, INVALID_GPU_SLOT, MAX_CONVEX_VERTICES, SHAPE_KIND_BOX, SHAPE_KIND_CAPSULE,
    SHAPE_KIND_CONVEX, SHAPE_KIND_SPHERE, SoaHostBuffers,
};
use crate::narrow_solve::{
    GpuContactManifold, GpuStaticPrim, KINEMATIC_RECOVERY_MAX_SPEED, KINEMATIC_RECOVERY_RATE,
    KINEMATIC_RECOVERY_SLOP_M, MANIFOLD_COLOR_SHIFT, MANIFOLD_FLAG_KINEMATIC_A, MANIFOLD_FLAG_KINEMATIC_B,
    MANIFOLD_FLAG_STATIC_B, MANIFOLD_UNCOLORED, MAX_MANIFOLD_POINTS, STATIC_PRIM_BOX, STATIC_PRIM_CAPSULE,
    STATIC_PRIM_HALF_SPACE, STATIC_PRIM_SPHERE, STATIC_PRIM_TRIANGLE, SolverConfig,
};

const TOUCH_EPS: f32 = 1.0e-6;
const TINY_SQ: f32 = 1.175_494_4e-35;

/// Scalar body state updated by [`solve_contact_point_xpbd`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct XpbdBodyState {
    /// World center-of-mass position `[x, y, z]`.
    pub position: [f32; 3],
    /// Unit quaternion `[x, y, z, w]` (body to world).
    pub orientation: [f32; 4],
    /// World linear velocity `[vx, vy, vz]`.
    pub linear_velocity: [f32; 3],
    /// Body-frame angular velocity `[wx, wy, wz]`.
    pub angular_velocity: [f32; 3],
    /// Inverse mass (`0.0` for static or kinematic).
    pub inv_mass: f32,
    /// Body-frame diagonal inverse inertia `[inv_ixx, inv_iyy, inv_izz]` (`[0; 3]` for static/kinematic).
    pub inv_inertia: [f32; 3],
}

/// Output of one [`solve_contact_point_xpbd`] update.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct XpbdPointOutput {
    /// Updated accumulated normal multiplier `lambda >= 0.0`.
    pub lambda: f32,
    /// Applied incremental normal multiplier `delta_lambda`.
    pub delta_lambda: f32,
    /// Generalized inverse mass `w = grad_C . (M^-1 grad_C)`.
    pub generalized_inv_mass: f32,
    /// Linear velocity delta applied to body A.
    pub dv_a: [f32; 3],
    /// Body-frame angular velocity delta applied to body A.
    pub dw_a: [f32; 3],
    /// Linear velocity delta applied to body B.
    pub dv_b: [f32; 3],
    /// Body-frame angular velocity delta applied to body B.
    pub dw_b: [f32; 3],
}

/// Output of [`color_contacts_oracle`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CpuColoringOutput {
    /// Assigned color per manifold (`0..max_gs_colors`), or `max_gs_colors` for Jacobi overflow.
    pub colors: Vec<u32>,
    /// Per-bucket manifold counts (`length = max_gs_colors + 1`; last entry is Jacobi overflow).
    pub color_counts: Vec<u32>,
    /// Compacted manifold indices ordered by color bucket `0..=max_gs_colors`.
    pub colored_indices: Vec<u32>,
    /// Number of Gauss-Seidel colors with at least one manifold.
    pub colors_used: u32,
    /// Number of manifolds that overflowed `max_gs_colors` into the Jacobi bucket.
    pub jacobi_count: u32,
}

#[inline]
fn add3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

#[inline]
fn sub3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

#[inline]
fn scale3(v: [f32; 3], s: f32) -> [f32; 3] {
    [v[0] * s, v[1] * s, v[2] * s]
}

#[inline]
fn neg3(v: [f32; 3]) -> [f32; 3] {
    [-v[0], -v[1], -v[2]]
}

#[inline]
fn dot3(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

#[inline]
fn cross3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

#[inline]
fn len_sq3(v: [f32; 3]) -> f32 {
    dot3(v, v)
}

#[inline]
fn quat_rotate(q: [f32; 4], v: [f32; 3]) -> [f32; 3] {
    let qv = [q[0], q[1], q[2]];
    let s = q[3];
    let t1 = cross3(qv, v);
    let t2 = [t1[0] + s * v[0], t1[1] + s * v[1], t1[2] + s * v[2]];
    let t3 = cross3(qv, t2);
    [v[0] + 2.0 * t3[0], v[1] + 2.0 * t3[1], v[2] + 2.0 * t3[2]]
}

#[inline]
fn quat_inv_rotate(q: [f32; 4], v: [f32; 3]) -> [f32; 3] {
    let qv = [q[0], q[1], q[2]];
    let s = q[3];
    let t1 = cross3(qv, v);
    let t2 = [t1[0] - s * v[0], t1[1] - s * v[1], t1[2] - s * v[2]];
    let t3 = cross3(qv, t2);
    [v[0] + 2.0 * t3[0], v[1] + 2.0 * t3[1], v[2] + 2.0 * t3[2]]
}

#[inline]
fn quat_mul(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    let av = [a[0], a[1], a[2]];
    let bv = [b[0], b[1], b[2]];
    let c = cross3(av, bv);
    let vx = (c[0] + a[3] * bv[0]) + b[3] * av[0];
    let vy = (c[1] + a[3] * bv[1]) + b[3] * av[1];
    let vz = (c[2] + a[3] * bv[2]) + b[3] * av[2];
    let s = a[3] * b[3] - dot3(av, bv);
    [vx, vy, vz, s]
}

#[inline]
fn quat_normalize(q: [f32; 4]) -> [f32; 4] {
    let l2 = (q[0] * q[0] + q[1] * q[1] + q[2] * q[2]) + q[3] * q[3];
    if l2 > TINY_SQ {
        let k = 1.0 / l2.sqrt();
        [k * q[0], k * q[1], k * q[2], k * q[3]]
    } else {
        [0.0, 0.0, 0.0, 1.0]
    }
}

/// Deterministic 32-bit pair-key priority for [`color_contacts_oracle`].
///
/// Bits 22..32 are a 10-bit Wang/Murmur3 hash of `(body_a, body_b)`. Bits 0..22 are
/// `(manifold_idx + 1)`, so two manifolds below 4,194,304 never tie. `color_work.wgsl` packs the
/// round in the top 6 bits and a 4-bit hash instead, because that shader clears body priorities
/// once per substep rather than once per round.
#[must_use]
pub fn pair_priority(body_a: u32, body_b: u32, manifold_idx: u32) -> u32 {
    let mut h = body_a.wrapping_mul(0x9e37_79b1) ^ body_b.wrapping_mul(0x85eb_ca77) ^ 0x27d4_eb2d;
    h ^= h >> 16;
    h = h.wrapping_mul(0x7feb_352d);
    h ^= h >> 15;
    h = h.wrapping_mul(0x846c_a68b);
    h ^= h >> 16;
    let bucket = (h & 0x03ff) << 22;
    let tie = (manifold_idx.wrapping_add(1)) & 0x003f_ffff;
    (bucket | tie).max(1)
}

/// Compute the initial XPBD velocity-space bias for one contact point.
///
/// When `post_integrate` is `true`, `positions` already include `h * v_pred`, so
/// `bias = -penetration / h - v_n_pred`. When `post_integrate` is `false` (direct solve from
/// pre-integrate poses), `bias = -penetration / h`.
#[must_use]
pub fn compute_contact_bias(
    a: &XpbdBodyState,
    b: &XpbdBodyState,
    normal: [f32; 3],
    point: [f32; 3],
    penetration: f32,
    h: f32,
    post_integrate: bool,
) -> f32 {
    let base = -penetration / h;
    if !post_integrate {
        return base;
    }
    let r_a = sub3(point, a.position);
    let r_b = sub3(point, b.position);
    let tau_a = quat_inv_rotate(a.orientation, cross3(r_a, normal));
    let tau_b = quat_inv_rotate(b.orientation, cross3(r_b, normal));
    let v_n_pred = dot3(normal, sub3(b.linear_velocity, a.linear_velocity)) + dot3(tau_b, b.angular_velocity)
        - dot3(tau_a, a.angular_velocity);
    base - v_n_pred
}

/// Separation speed in m/s that the velocity projection leaves at a contact with a kinematic body.
///
/// The position solve removes the whole penetration within one substep, and the projection then
/// brings the normal velocity to zero. A body that already overlapped a kinematic obstacle before
/// the frame therefore needs an explicit speed to move away from it. Only overlap that no motion
/// of the frame explains counts: the dynamic body's substep motion and the obstacle's approach over
/// the whole frame are taken out first, so landing on an obstacle, resting on it and being carried
/// by it all give `0.0`.
///
/// `dynamic_normal_speed` and `kinematic_normal_speed` are each body's contribution to the relative
/// normal velocity at the contact point (positive separates). `init_manifolds.wgsl` evaluates the
/// same expression and keeps the largest value over the points of a manifold.
#[must_use]
pub fn kinematic_recovery_speed(
    penetration: f32,
    dynamic_normal_speed: f32,
    kinematic_normal_speed: f32,
    h: f32,
    frame_dt: f32,
) -> f32 {
    let overlap = penetration + dynamic_normal_speed * h - (-kinematic_normal_speed).max(0.0) * frame_dt;
    ((overlap - KINEMATIC_RECOVERY_SLOP_M) * KINEMATIC_RECOVERY_RATE).clamp(0.0, KINEMATIC_RECOVERY_MAX_SPEED)
}

/// Contact point geometry and constraint parameters for [`solve_contact_point_xpbd`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct XpbdPointConstraint {
    /// Unit contact normal pointing from body A to body B.
    pub normal: [f32; 3],
    /// World-space contact point.
    pub point: [f32; 3],
    /// Position-error velocity bias `(-penetration / h - v_n_pred)` or `-penetration / h`.
    pub bias: f32,
    /// XPBD compliance `alpha` (`0.0` for hard contact).
    pub compliance: f32,
}

/// Evaluate one XPBD unilateral contact point in the exact documented `f32` operation order
/// (spec 146 § 2) and return the updated multiplier and body velocity deltas.
///
/// Does not mutate `a` or `b` in place so callers can apply deltas immediately (Gauss-Seidel)
/// or accumulate and average them across contacts (Jacobi).
#[must_use]
pub fn solve_contact_point_xpbd(
    a: &XpbdBodyState,
    b: &XpbdBodyState,
    contact: XpbdPointConstraint,
    h: f32,
    lambda_prev: f32,
) -> XpbdPointOutput {
    let normal = contact.normal;
    let point = contact.point;
    let bias = contact.bias;
    let compliance = contact.compliance;
    let r_a = sub3(point, a.position);
    let r_b = sub3(point, b.position);
    let tau_a = quat_inv_rotate(a.orientation, cross3(r_a, normal));
    let tau_b = quat_inv_rotate(b.orientation, cross3(r_b, normal));

    // Step 1: alpha_tilde = alpha / (dt * dt)
    let alpha_tilde = compliance / (h * h);

    // Step 2: w = grad_C . (M^-1 grad_C) with diagonal body-frame inverse inertia
    let inv_i_tau_a = [
        a.inv_inertia[0] * tau_a[0],
        a.inv_inertia[1] * tau_a[1],
        a.inv_inertia[2] * tau_a[2],
    ];
    let inv_i_tau_b = [
        b.inv_inertia[0] * tau_b[0],
        b.inv_inertia[1] * tau_b[1],
        b.inv_inertia[2] * tau_b[2],
    ];
    let w_a = a.inv_mass + dot3(tau_a, inv_i_tau_a);
    let w_b = b.inv_mass + dot3(tau_b, inv_i_tau_b);
    let w = w_a + w_b;
    let denom = w + alpha_tilde;
    if denom <= 1.0e-20 {
        return XpbdPointOutput {
            lambda: lambda_prev,
            ..XpbdPointOutput::default()
        };
    }

    // Step 3: delta_lambda = (-C - alpha_tilde * lambda) / (w + alpha_tilde)
    let v_n = dot3(normal, sub3(b.linear_velocity, a.linear_velocity)) + dot3(tau_b, b.angular_velocity)
        - dot3(tau_a, a.angular_velocity);
    let c_val = bias + v_n;
    let mut delta_lambda = (-c_val - alpha_tilde * lambda_prev) / denom;

    // Step 4: unilateral clamp so lambda never goes negative
    if lambda_prev + delta_lambda < 0.0 {
        delta_lambda = -lambda_prev;
    }

    // Step 5: lambda = lambda + delta_lambda, delta_v = M^-1 grad_C * delta_lambda
    let lambda = lambda_prev + delta_lambda;
    let dv_a = scale3(normal, -(a.inv_mass * delta_lambda));
    let dw_a = scale3(inv_i_tau_a, -delta_lambda);
    let dv_b = scale3(normal, b.inv_mass * delta_lambda);
    let dw_b = scale3(inv_i_tau_b, delta_lambda);

    XpbdPointOutput {
        lambda,
        delta_lambda,
        generalized_inv_mass: w,
        dv_a,
        dw_a,
        dv_b,
        dw_b,
    }
}

/// Apply the post-solve position and orientation update corresponding to the solver velocity change
/// `(v - v_pred, w - w_pred)` over substep `h`.
#[must_use]
pub fn apply_post_solve_pose(
    pos: [f32; 3],
    orientation: [f32; 4],
    v: [f32; 3],
    w: [f32; 3],
    v_pred: [f32; 3],
    w_pred: [f32; 3],
    h: f32,
) -> ([f32; 3], [f32; 4]) {
    let dv = sub3(v, v_pred);
    let dw = sub3(w, w_pred);
    let pos_new = [pos[0] + h * dv[0], pos[1] + h * dv[1], pos[2] + h * dv[2]];
    let dw_world = quat_rotate(orientation, dw);
    let dr = [h * dw_world[0], h * dw_world[1], h * dw_world[2]];
    let dq = quat_normalize([0.5 * dr[0], 0.5 * dr[1], 0.5 * dr[2], 1.0]);
    let q_new = quat_normalize(quat_mul(dq, orientation));
    (pos_new, q_new)
}

/// CPU oracle for Luby / Jones-Plassmann contact graph coloring.
///
/// `body_max` is cleared every round, so priorities do not pack a round index. The GPU shader
/// `color_work.wgsl` does, because it clears `body_max_prio` once per substep. Both refuse two
/// dynamic bodies in one color: the low 22 bits are a unique manifold index.
#[must_use]
pub fn color_contacts_oracle(
    manifolds: &[GpuContactManifold],
    body_count: usize,
    max_gs_colors: u32,
) -> CpuColoringOutput {
    let m = manifolds.len();
    let mut colors = vec![MANIFOLD_UNCOLORED; m];
    let mut color_counts = vec![0u32; (max_gs_colors as usize) + 1];
    let mut body_max = vec![0u32; body_count];
    let mut remaining = m;
    let mut colors_used = 0u32;

    for round in 0..max_gs_colors {
        if remaining == 0 {
            break;
        }
        body_max.fill(0);
        for (c, mf) in manifolds.iter().enumerate() {
            if colors[c] != MANIFOLD_UNCOLORED {
                continue;
            }
            let prio = pair_priority(mf.body_a, mf.body_b, c as u32);
            if mf.is_dynamic_a() && (mf.body_a as usize) < body_count {
                body_max[mf.body_a as usize] = body_max[mf.body_a as usize].max(prio);
            }
            if mf.is_dynamic_b() && (mf.body_b as usize) < body_count {
                body_max[mf.body_b as usize] = body_max[mf.body_b as usize].max(prio);
            }
        }
        for (c, mf) in manifolds.iter().enumerate() {
            if colors[c] != MANIFOLD_UNCOLORED {
                continue;
            }
            let prio = pair_priority(mf.body_a, mf.body_b, c as u32);
            let win_a = !mf.is_dynamic_a()
                || ((mf.body_a as usize) < body_count && body_max[mf.body_a as usize] == prio);
            let win_b = !mf.is_dynamic_b()
                || ((mf.body_b as usize) < body_count && body_max[mf.body_b as usize] == prio);
            if win_a && win_b {
                colors[c] = round;
                color_counts[round as usize] += 1;
                remaining -= 1;
                colors_used = round + 1;
            }
        }
    }

    let jacobi_bucket = max_gs_colors as usize;
    let mut jacobi_count = 0u32;
    for col in &mut colors {
        if *col == MANIFOLD_UNCOLORED {
            *col = max_gs_colors;
            jacobi_count += 1;
        }
    }
    color_counts[jacobi_bucket] = jacobi_count;

    let mut offsets = vec![0usize; jacobi_bucket + 1];
    let mut acc = 0usize;
    for (dst, &cnt) in offsets.iter_mut().zip(&color_counts) {
        *dst = acc;
        acc += cnt as usize;
    }
    let mut cursors = offsets;
    let mut colored_indices = vec![0u32; m];
    for (c, &col) in colors.iter().enumerate() {
        let bucket = col as usize;
        colored_indices[cursors[bucket]] = c as u32;
        cursors[bucket] += 1;
    }

    CpuColoringOutput {
        colors,
        color_counts,
        colored_indices,
        colors_used,
        jacobi_count,
    }
}

/// Narrowphase CPU oracle for one dynamic/kinematic body pair `(slot_a, slot_b)`.
///
/// Returns `None` when the shapes do not overlap, when both bodies are kinematic, or when a
/// convex hull exceeds [`MAX_CONVEX_VERTICES`].
#[must_use]
pub fn narrowphase_pair_oracle(
    host: &SoaHostBuffers,
    slot_a: u32,
    slot_b: u32,
    compliance: f32,
) -> Option<GpuContactManifold> {
    let a = slot_a as usize;
    let b = slot_b as usize;
    if a >= host.len() || b >= host.len() || a == b {
        return None;
    }
    let fa = host.flags[a];
    let fb = host.flags[b];
    let kin_a = fa.body_type != BODY_TYPE_DYNAMIC || host.inv_mass_inertia[a].data[0] <= 0.0;
    let kin_b = fb.body_type != BODY_TYPE_DYNAMIC || host.inv_mass_inertia[b].data[0] <= 0.0;
    if kin_a && kin_b {
        return None;
    }

    let kind_a = fa.shape_kind;
    let kind_b = fb.shape_kind;
    if kind_a == SHAPE_KIND_CONVEX && host.shape[a].words[1] as usize > MAX_CONVEX_VERTICES {
        return None;
    }
    if kind_b == SHAPE_KIND_CONVEX && host.shape[b].words[1] as usize > MAX_CONVEX_VERTICES {
        return None;
    }

    let pos_a = [
        host.position[a].data[0],
        host.position[a].data[1],
        host.position[a].data[2],
    ];
    let pos_b = [
        host.position[b].data[0],
        host.position[b].data[1],
        host.position[b].data[2],
    ];
    let q_a = host.orientation[a].data;
    let q_b = host.orientation[b].data;
    let shp_a = host.shape[a].words;
    let shp_b = host.shape[b].words;

    let (normal, pts) = match (kind_a, kind_b) {
        (SHAPE_KIND_SPHERE, SHAPE_KIND_SPHERE) => sphere_vs_sphere(pos_a, q_a, shp_a, pos_b, q_b, shp_b)?,
        (SHAPE_KIND_SPHERE, SHAPE_KIND_BOX) => sphere_vs_box(pos_a, q_a, shp_a, pos_b, q_b, shp_b)?,
        (SHAPE_KIND_BOX, SHAPE_KIND_SPHERE) => {
            let (n, pts) = sphere_vs_box(pos_b, q_b, shp_b, pos_a, q_a, shp_a)?;
            (neg3(n), pts)
        }
        (SHAPE_KIND_BOX, SHAPE_KIND_BOX) => box_vs_box(pos_a, q_a, shp_a, pos_b, q_b, shp_b)?,
        (SHAPE_KIND_SPHERE, SHAPE_KIND_CAPSULE) => sphere_vs_capsule(pos_a, q_a, shp_a, pos_b, q_b, shp_b)?,
        (SHAPE_KIND_CAPSULE, SHAPE_KIND_SPHERE) => {
            let (n, pts) = sphere_vs_capsule(pos_b, q_b, shp_b, pos_a, q_a, shp_a)?;
            (neg3(n), pts)
        }
        _ => return None,
    };

    let mut flags = MANIFOLD_UNCOLORED << MANIFOLD_COLOR_SHIFT;
    if kin_a {
        flags |= MANIFOLD_FLAG_KINEMATIC_A;
    }
    if kin_b {
        flags |= MANIFOLD_FLAG_KINEMATIC_B;
    }
    Some(GpuContactManifold::new(
        slot_a, slot_b, flags, normal, compliance, &pts,
    ))
}

/// Narrowphase CPU oracle for one dynamic body `slot_a` against one [`GpuStaticPrim`].
#[must_use]
pub fn narrowphase_static_oracle(
    host: &SoaHostBuffers,
    slot_a: u32,
    prim: &GpuStaticPrim,
    compliance: f32,
) -> Option<GpuContactManifold> {
    let a = slot_a as usize;
    if a >= host.len() {
        return None;
    }
    let fa = host.flags[a];
    if fa.body_type != BODY_TYPE_DYNAMIC || host.inv_mass_inertia[a].data[0] <= 0.0 {
        return None;
    }
    let pos_a = [
        host.position[a].data[0],
        host.position[a].data[1],
        host.position[a].data[2],
    ];
    let q_a = host.orientation[a].data;
    let shp_a = host.shape[a].words;
    let (normal, pts) = match (fa.shape_kind, prim.kind()) {
        (SHAPE_KIND_BOX, STATIC_PRIM_BOX) => {
            let b_shp = [
                prim.p2[0].to_bits(),
                prim.p2[1].to_bits(),
                prim.p2[2].to_bits(),
                0,
            ];
            box_vs_box(
                pos_a,
                q_a,
                shp_a,
                [prim.p0[0], prim.p0[1], prim.p0[2]],
                prim.p1,
                b_shp,
            )?
        }
        (SHAPE_KIND_BOX, STATIC_PRIM_HALF_SPACE) => box_vs_half_space(
            pos_a,
            q_a,
            shp_a,
            [prim.p0[0], prim.p0[1], prim.p0[2]],
            prim.p1[0],
        )?,
        (SHAPE_KIND_SPHERE, STATIC_PRIM_HALF_SPACE) => sphere_vs_half_space(
            pos_a,
            q_a,
            shp_a,
            [prim.p0[0], prim.p0[1], prim.p0[2]],
            prim.p1[0],
        )?,
        (SHAPE_KIND_SPHERE, STATIC_PRIM_SPHERE) => {
            let b_shp = [prim.p1[0].to_bits(), 0, 0, 0];
            sphere_vs_sphere(
                pos_a,
                q_a,
                shp_a,
                [prim.p0[0], prim.p0[1], prim.p0[2]],
                [0.0, 0.0, 0.0, 1.0],
                b_shp,
            )?
        }
        (SHAPE_KIND_SPHERE, STATIC_PRIM_BOX) => {
            let b_shp = [
                prim.p2[0].to_bits(),
                prim.p2[1].to_bits(),
                prim.p2[2].to_bits(),
                0,
            ];
            sphere_vs_box(
                pos_a,
                q_a,
                shp_a,
                [prim.p0[0], prim.p0[1], prim.p0[2]],
                prim.p1,
                b_shp,
            )?
        }
        (_, STATIC_PRIM_TRIANGLE | STATIC_PRIM_CAPSULE) => return None,
        _ => return None,
    };
    let flags = MANIFOLD_FLAG_STATIC_B | (MANIFOLD_UNCOLORED << MANIFOLD_COLOR_SHIFT);
    Some(GpuContactManifold::new(
        slot_a,
        INVALID_GPU_SLOT,
        flags,
        normal,
        compliance,
        &pts,
    ))
}

fn sphere_world_center(pos: [f32; 3], q: [f32; 4], shp: [u32; 4]) -> ([f32; 3], f32) {
    let r = f32::from_bits(shp[0]);
    if shp[1] == 0 && shp[2] == 0 && shp[3] == 0 {
        (pos, r)
    } else {
        let local_c = [
            f32::from_bits(shp[1]),
            f32::from_bits(shp[2]),
            f32::from_bits(shp[3]),
        ];
        (add3(pos, quat_rotate(q, local_c)), r)
    }
}

type ContactResult = Option<([f32; 3], Vec<([f32; 3], f32)>)>;

fn sphere_vs_sphere(
    pos_a: [f32; 3],
    q_a: [f32; 4],
    shp_a: [u32; 4],
    pos_b: [f32; 3],
    q_b: [f32; 4],
    shp_b: [u32; 4],
) -> ContactResult {
    let (c_a, r_a) = sphere_world_center(pos_a, q_a, shp_a);
    let (c_b, r_b) = sphere_world_center(pos_b, q_b, shp_b);
    let delta = sub3(c_b, c_a);
    let dist = len_sq3(delta).sqrt();
    let r_sum = r_a + r_b;
    let raw_pen = r_sum - dist;
    if raw_pen < -TOUCH_EPS {
        return None;
    }
    let pen = raw_pen.max(0.0);
    let n = if dist > 1.0e-7 {
        scale3(delta, 1.0 / dist)
    } else {
        [1.0, 0.0, 0.0]
    };
    let pt = add3(c_a, scale3(n, r_a - 0.5 * pen));
    Some((n, vec![(pt, pen)]))
}

fn sphere_vs_capsule(
    pos_a: [f32; 3],
    q_a: [f32; 4],
    shp_a: [u32; 4],
    pos_b: [f32; 3],
    q_b: [f32; 4],
    shp_b: [u32; 4],
) -> ContactResult {
    let (c_a, r_a) = sphere_world_center(pos_a, q_a, shp_a);
    let r_b = f32::from_bits(shp_b[0]);
    let hh_b = f32::from_bits(shp_b[1]);
    let axis = quat_rotate(q_b, [0.0, hh_b, 0.0]);
    let p0 = sub3(pos_b, axis);
    let p1 = add3(pos_b, axis);
    let ab = sub3(p1, p0);
    let ab_sq = len_sq3(ab);
    let t = if ab_sq > 1.0e-12 {
        (dot3(sub3(c_a, p0), ab) / ab_sq).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let closest = add3(p0, scale3(ab, t));
    let delta = sub3(closest, c_a);
    let dist = len_sq3(delta).sqrt();
    let r_sum = r_a + r_b;
    let raw_pen = r_sum - dist;
    if raw_pen < -TOUCH_EPS {
        return None;
    }
    let pen = raw_pen.max(0.0);
    let n = if dist > 1.0e-7 {
        scale3(delta, 1.0 / dist)
    } else {
        [1.0, 0.0, 0.0]
    };
    let pt = add3(c_a, scale3(n, r_a - 0.5 * pen));
    Some((n, vec![(pt, pen)]))
}

fn sphere_vs_box(
    pos_a: [f32; 3],
    q_a: [f32; 4],
    shp_a: [u32; 4],
    pos_b: [f32; 3],
    q_b: [f32; 4],
    shp_b: [u32; 4],
) -> ContactResult {
    let (c_a, r_a) = sphere_world_center(pos_a, q_a, shp_a);
    let half_b = [
        f32::from_bits(shp_b[0]),
        f32::from_bits(shp_b[1]),
        f32::from_bits(shp_b[2]),
    ];
    let local_c = quat_inv_rotate(q_b, sub3(c_a, pos_b));
    let clamped = [
        local_c[0].clamp(-half_b[0], half_b[0]),
        local_c[1].clamp(-half_b[1], half_b[1]),
        local_c[2].clamp(-half_b[2], half_b[2]),
    ];
    let diff = sub3(clamped, local_c);
    let dist_sq = len_sq3(diff);
    if dist_sq > 1.0e-12 {
        let dist = dist_sq.sqrt();
        let raw_pen = r_a - dist;
        if raw_pen < -TOUCH_EPS {
            return None;
        }
        let pen = raw_pen.max(0.0);
        let n_local = scale3(diff, 1.0 / dist);
        let n = quat_rotate(q_b, n_local);
        let pt_b = add3(pos_b, quat_rotate(q_b, clamped));
        let pt = sub3(pt_b, scale3(n, 0.5 * pen));
        Some((n, vec![(pt, pen)]))
    } else {
        let mut best_axis = 0usize;
        let mut best_depth = half_b[0] - local_c[0].abs();
        for axis in 1..3 {
            let depth = half_b[axis] - local_c[axis].abs();
            if depth < best_depth {
                best_depth = depth;
                best_axis = axis;
            }
        }
        let sign = if local_c[best_axis] >= 0.0 { 1.0 } else { -1.0 };
        let mut n_local = [0.0_f32; 3];
        n_local[best_axis] = -sign;
        let mut face_pt = local_c;
        face_pt[best_axis] = sign * half_b[best_axis];
        let n = quat_rotate(q_b, n_local);
        let pt = add3(pos_b, quat_rotate(q_b, face_pt));
        Some((n, vec![(pt, r_a + best_depth)]))
    }
}

fn sphere_vs_half_space(
    pos_a: [f32; 3],
    q_a: [f32; 4],
    shp_a: [u32; 4],
    plane_n: [f32; 3],
    offset: f32,
) -> ContactResult {
    let (c_a, r_a) = sphere_world_center(pos_a, q_a, shp_a);
    let signed_dist = dot3(plane_n, c_a) - offset;
    let raw_pen = r_a - signed_dist;
    if raw_pen < -TOUCH_EPS {
        return None;
    }
    let pen = raw_pen.max(0.0);
    let n = neg3(plane_n);
    let pt = sub3(c_a, scale3(plane_n, r_a - 0.5 * pen));
    Some((n, vec![(pt, pen)]))
}

fn box_axes(q: [f32; 4]) -> [[f32; 3]; 3] {
    [
        quat_rotate(q, [1.0, 0.0, 0.0]),
        quat_rotate(q, [0.0, 1.0, 0.0]),
        quat_rotate(q, [0.0, 0.0, 1.0]),
    ]
}

fn box_vs_half_space(
    pos_a: [f32; 3],
    q_a: [f32; 4],
    shp_a: [u32; 4],
    plane_n: [f32; 3],
    offset: f32,
) -> ContactResult {
    let half_a = [
        f32::from_bits(shp_a[0]),
        f32::from_bits(shp_a[1]),
        f32::from_bits(shp_a[2]),
    ];
    let axes = box_axes(q_a);
    let mut cands = Vec::with_capacity(8);
    for sx in [-1.0_f32, 1.0] {
        for sy in [-1.0_f32, 1.0] {
            for sz in [-1.0_f32, 1.0] {
                let corner = add3(
                    pos_a,
                    add3(
                        scale3(axes[0], sx * half_a[0]),
                        add3(scale3(axes[1], sy * half_a[1]), scale3(axes[2], sz * half_a[2])),
                    ),
                );
                let raw_pen = offset - dot3(plane_n, corner);
                if raw_pen >= -TOUCH_EPS {
                    cands.push((corner, raw_pen.max(0.0)));
                }
            }
        }
    }
    if cands.is_empty() {
        return None;
    }
    let reduced = reduce_manifold_4(&cands, neg3(plane_n));
    Some((neg3(plane_n), reduced))
}

fn box_vs_box(
    pos_a: [f32; 3],
    q_a: [f32; 4],
    shp_a: [u32; 4],
    pos_b: [f32; 3],
    q_b: [f32; 4],
    shp_b: [u32; 4],
) -> ContactResult {
    let ha = [
        f32::from_bits(shp_a[0]),
        f32::from_bits(shp_a[1]),
        f32::from_bits(shp_a[2]),
    ];
    let hb = [
        f32::from_bits(shp_b[0]),
        f32::from_bits(shp_b[1]),
        f32::from_bits(shp_b[2]),
    ];
    let ra = box_axes(q_a);
    let rb = box_axes(q_b);
    let t_world = sub3(pos_b, pos_a);
    let t_a = [dot3(t_world, ra[0]), dot3(t_world, ra[1]), dot3(t_world, ra[2])];

    let mut c = [[0.0_f32; 3]; 3];
    let mut abs_c = [[0.0_f32; 3]; 3];
    for i in 0..3 {
        for j in 0..3 {
            c[i][j] = dot3(ra[i], rb[j]);
            abs_c[i][j] = c[i][j].abs() + 1.0e-6;
        }
    }

    let mut min_pen = f32::INFINITY;
    let mut best_axis = 0u32;
    let mut best_normal = [0.0, 1.0, 0.0];

    // 3 faces of A
    for i in 0..3 {
        let proj_a = ha[i];
        let proj_b = hb[0] * abs_c[i][0] + hb[1] * abs_c[i][1] + hb[2] * abs_c[i][2];
        let sep = t_a[i].abs() - (proj_a + proj_b);
        if sep > TOUCH_EPS {
            return None;
        }
        let pen = (-sep).max(0.0);
        if pen < min_pen {
            min_pen = pen;
            best_axis = i as u32;
            best_normal = ra[i];
        }
    }
    // 3 faces of B
    for j in 0..3 {
        let tb = dot3(t_world, rb[j]);
        let proj_a = ha[0] * abs_c[0][j] + ha[1] * abs_c[1][j] + ha[2] * abs_c[2][j];
        let proj_b = hb[j];
        let sep = tb.abs() - (proj_a + proj_b);
        if sep > TOUCH_EPS {
            return None;
        }
        let pen = (-sep).max(0.0);
        if pen < min_pen - 1.0e-5 {
            min_pen = pen;
            best_axis = (3 + j) as u32;
            best_normal = rb[j];
        }
    }

    let mut normal = best_normal;
    if dot3(normal, t_world) < 0.0 {
        normal = neg3(normal);
    }

    // Reference / incident face clipping (Sutherland-Hodgman)
    let (ref_pos, ref_axes, ref_h, ref_axis_idx, ref_n, inc_pos, inc_axes, inc_h) = if best_axis < 3 {
        (pos_a, ra, ha, best_axis as usize, normal, pos_b, rb, hb)
    } else {
        (
            pos_b,
            rb,
            hb,
            (best_axis - 3) as usize,
            neg3(normal),
            pos_a,
            ra,
            ha,
        )
    };

    let mut inc_axis_idx = 0usize;
    let mut inc_sign = 1.0_f32;
    let mut min_dot = f32::INFINITY;
    for (k, &axis) in inc_axes.iter().enumerate() {
        let d = dot3(axis, ref_n);
        if d < min_dot {
            min_dot = d;
            inc_axis_idx = k;
            inc_sign = 1.0;
        }
        if -d < min_dot {
            min_dot = -d;
            inc_axis_idx = k;
            inc_sign = -1.0;
        }
    }
    let iu = (inc_axis_idx + 1) % 3;
    let iv = (inc_axis_idx + 2) % 3;
    let inc_center = add3(
        inc_pos,
        scale3(inc_axes[inc_axis_idx], inc_sign * inc_h[inc_axis_idx]),
    );
    let du = scale3(inc_axes[iu], inc_h[iu]);
    let dv = scale3(inc_axes[iv], inc_h[iv]);
    let mut poly = vec![
        sub3(sub3(inc_center, du), dv),
        sub3(add3(inc_center, du), dv),
        add3(add3(inc_center, du), dv),
        add3(sub3(inc_center, du), dv),
    ];

    let ru = (ref_axis_idx + 1) % 3;
    let rv = (ref_axis_idx + 2) % 3;
    let clip_planes = [
        (ref_axes[ru], dot3(ref_pos, ref_axes[ru]) + ref_h[ru]),
        (neg3(ref_axes[ru]), -dot3(ref_pos, ref_axes[ru]) + ref_h[ru]),
        (ref_axes[rv], dot3(ref_pos, ref_axes[rv]) + ref_h[rv]),
        (neg3(ref_axes[rv]), -dot3(ref_pos, ref_axes[rv]) + ref_h[rv]),
    ];
    for (pn, pd) in clip_planes {
        poly = clip_polygon_plane(&poly, pn, pd);
        if poly.is_empty() {
            return None;
        }
    }

    let ref_plane_d = dot3(ref_pos, ref_n) + ref_h[ref_axis_idx];
    let mut cands = Vec::with_capacity(poly.len());
    for p in poly {
        let raw_pen = ref_plane_d - dot3(p, ref_n);
        if raw_pen >= -TOUCH_EPS {
            let pen = raw_pen.max(0.0);
            let contact_pt = add3(p, scale3(ref_n, 0.5 * pen));
            cands.push((contact_pt, pen));
        }
    }
    if cands.is_empty() {
        return None;
    }
    Some((normal, reduce_manifold_4(&cands, normal)))
}

fn clip_polygon_plane(poly: &[[f32; 3]], plane_n: [f32; 3], plane_d: f32) -> Vec<[f32; 3]> {
    let mut out = Vec::with_capacity(poly.len() + 1);
    let n = poly.len();
    for i in 0..n {
        let a = poly[i];
        let b = poly[(i + 1) % n];
        let da = dot3(a, plane_n) - plane_d;
        let db = dot3(b, plane_n) - plane_d;
        let in_a = da <= 1.0e-5;
        let in_b = db <= 1.0e-5;
        if in_a {
            out.push(a);
        }
        if in_a != in_b {
            let denom = da - db;
            if denom.abs() > 1.0e-12 {
                let t = (da / denom).clamp(0.0, 1.0);
                out.push(add3(a, scale3(sub3(b, a), t)));
            }
        }
    }
    out
}

fn reduce_manifold_4(cands: &[([f32; 3], f32)], normal: [f32; 3]) -> Vec<([f32; 3], f32)> {
    if cands.len() <= MAX_MANIFOLD_POINTS {
        return cands.to_vec();
    }
    let mut i0 = 0usize;
    for (i, &(_, pen)) in cands.iter().enumerate().skip(1) {
        if pen > cands[i0].1 {
            i0 = i;
        }
    }
    let mut i1 = i0;
    let mut max_d2 = -1.0_f32;
    for (i, &(p, _)) in cands.iter().enumerate() {
        let d2 = len_sq3(sub3(p, cands[i0].0));
        if d2 > max_d2 {
            max_d2 = d2;
            i1 = i;
        }
    }
    let mut i2 = i1;
    let mut max_area = -1.0_f32;
    let e01 = sub3(cands[i1].0, cands[i0].0);
    for (i, &(p, _)) in cands.iter().enumerate() {
        let area = dot3(cross3(e01, sub3(p, cands[i0].0)), normal).abs();
        if area > max_area {
            max_area = area;
            i2 = i;
        }
    }
    let mut i3 = i2;
    let mut max_quad = -1.0_f32;
    for (i, &(p, _)) in cands.iter().enumerate() {
        if i == i0 || i == i1 || i == i2 {
            continue;
        }
        let a0 = dot3(
            cross3(sub3(cands[i1].0, cands[i0].0), sub3(p, cands[i0].0)),
            normal,
        )
        .abs();
        let a1 = dot3(
            cross3(sub3(cands[i2].0, cands[i1].0), sub3(p, cands[i1].0)),
            normal,
        )
        .abs();
        let a2 = dot3(
            cross3(sub3(cands[i0].0, cands[i2].0), sub3(p, cands[i2].0)),
            normal,
        )
        .abs();
        let score = a0.max(a1).max(a2);
        if score > max_quad {
            max_quad = score;
            i3 = i;
        }
    }
    vec![cands[i0], cands[i1], cands[i2], cands[i3]]
}

/// Run one CPU XPBD colored Gauss-Seidel + Jacobi-overflow solve over `manifolds` on `host`,
/// updating velocities, applying post-solve poses, and clearing forces/torques when requested.
pub fn solve_cpu_xpbd_oracle(
    host: &mut SoaHostBuffers,
    manifolds: &mut [GpuContactManifold],
    h: f32,
    post_integrate: bool,
    clear_forces: bool,
    config: SolverConfig,
) -> CpuColoringOutput {
    let n = host.len();
    let v_pred: Vec<[f32; 3]> = host
        .linear_velocity
        .iter()
        .map(|v| [v.data[0], v.data[1], v.data[2]])
        .collect();
    let w_pred: Vec<[f32; 3]> = host
        .angular_velocity
        .iter()
        .map(|w| [w.data[0], w.data[1], w.data[2]])
        .collect();

    let static_body = XpbdBodyState {
        orientation: [0.0, 0.0, 0.0, 1.0],
        ..XpbdBodyState::default()
    };

    for mf in manifolds.iter_mut() {
        let a = body_state_from_host(host, mf.body_a);
        let b = if mf.is_static_b() {
            static_body
        } else {
            body_state_from_host(host, mf.body_b)
        };
        let normal = [
            mf.normal_compliance[0],
            mf.normal_compliance[1],
            mf.normal_compliance[2],
        ];
        mf.lambdas = [0.0; 4];
        for j in 0..(mf.point_count as usize).min(MAX_MANIFOLD_POINTS) {
            let pt = [mf.points[j][0], mf.points[j][1], mf.points[j][2]];
            let pen = mf.points[j][3];
            mf.biases[j] = compute_contact_bias(&a, &b, normal, pt, pen, h, post_integrate);
        }
    }

    let coloring = color_contacts_oracle(manifolds, n, config.max_gs_colors);
    for (mf, &col) in manifolds.iter_mut().zip(&coloring.colors) {
        let stored = if col < config.max_gs_colors {
            col
        } else {
            MANIFOLD_UNCOLORED
        };
        mf.flags = (mf.flags & 0xff) | (stored << MANIFOLD_COLOR_SHIFT);
    }

    let mut offsets = vec![0usize; (config.max_gs_colors as usize) + 1];
    let mut acc = 0usize;
    for (dst, &cnt) in offsets.iter_mut().zip(&coloring.color_counts) {
        *dst = acc;
        acc += cnt as usize;
    }

    for _ in 0..config.iterations {
        for (&start, &cnt_u32) in offsets
            .iter()
            .zip(&coloring.color_counts)
            .take(config.max_gs_colors as usize)
        {
            let count = cnt_u32 as usize;
            for &m_idx in &coloring.colored_indices[start..start + count] {
                let mf = &mut manifolds[m_idx as usize];
                let mut a = body_state_from_host(host, mf.body_a);
                let mut b = if mf.is_static_b() {
                    static_body
                } else {
                    body_state_from_host(host, mf.body_b)
                };
                let normal = [
                    mf.normal_compliance[0],
                    mf.normal_compliance[1],
                    mf.normal_compliance[2],
                ];
                let compliance = mf.normal_compliance[3];
                let pt_count = (mf.point_count as usize).min(MAX_MANIFOLD_POINTS);
                for j in 0..pt_count {
                    let pt = [mf.points[j][0], mf.points[j][1], mf.points[j][2]];
                    let out = solve_contact_point_xpbd(
                        &a,
                        &b,
                        XpbdPointConstraint {
                            normal,
                            point: pt,
                            bias: mf.biases[j],
                            compliance,
                        },
                        h,
                        mf.lambdas[j],
                    );
                    mf.lambdas[j] = out.lambda;
                    a.linear_velocity = add3(a.linear_velocity, out.dv_a);
                    a.angular_velocity = add3(a.angular_velocity, out.dw_a);
                    b.linear_velocity = add3(b.linear_velocity, out.dv_b);
                    b.angular_velocity = add3(b.angular_velocity, out.dw_b);
                }
                if config.friction > 0.0 {
                    for j in 0..pt_count {
                        if mf.lambdas[j] > 0.0 {
                            let pt = [mf.points[j][0], mf.points[j][1], mf.points[j][2]];
                            apply_friction_point(&mut a, &mut b, normal, pt, mf.lambdas[j], config.friction);
                        }
                    }
                }
                write_body_vel_to_host(host, mf.body_a, &a);
                if !mf.is_static_b() {
                    write_body_vel_to_host(host, mf.body_b, &b);
                }
            }
        }

        let j_bucket = config.max_gs_colors as usize;
        let j_count = coloring.color_counts[j_bucket] as usize;
        if j_count > 0 {
            let mut sum_dv = vec![[0.0_f32; 3]; n];
            let mut sum_dw = vec![[0.0_f32; 3]; n];
            let mut counts = vec![0u32; n];
            let start = offsets[j_bucket];
            for &m_idx in &coloring.colored_indices[start..start + j_count] {
                let mf = &mut manifolds[m_idx as usize];
                let a0 = body_state_from_host(host, mf.body_a);
                let b0 = if mf.is_static_b() {
                    static_body
                } else {
                    body_state_from_host(host, mf.body_b)
                };
                let mut a = a0;
                let mut b = b0;
                let normal = [
                    mf.normal_compliance[0],
                    mf.normal_compliance[1],
                    mf.normal_compliance[2],
                ];
                let compliance = mf.normal_compliance[3];
                for j in 0..(mf.point_count as usize).min(MAX_MANIFOLD_POINTS) {
                    let pt = [mf.points[j][0], mf.points[j][1], mf.points[j][2]];
                    let out = solve_contact_point_xpbd(
                        &a,
                        &b,
                        XpbdPointConstraint {
                            normal,
                            point: pt,
                            bias: mf.biases[j],
                            compliance,
                        },
                        h,
                        mf.lambdas[j],
                    );
                    mf.lambdas[j] = out.lambda;
                    a.linear_velocity = add3(a.linear_velocity, out.dv_a);
                    a.angular_velocity = add3(a.angular_velocity, out.dw_a);
                    b.linear_velocity = add3(b.linear_velocity, out.dv_b);
                    b.angular_velocity = add3(b.angular_velocity, out.dw_b);
                }
                // Same post-normal Coulomb friction as the colored Gauss-Seidel loop. The averaged
                // Jacobi delta must include it, or overflow contacts stay frictionless.
                if config.friction > 0.0 {
                    for j in 0..(mf.point_count as usize).min(MAX_MANIFOLD_POINTS) {
                        if mf.lambdas[j] > 0.0 {
                            let pt = [mf.points[j][0], mf.points[j][1], mf.points[j][2]];
                            apply_friction_point(&mut a, &mut b, normal, pt, mf.lambdas[j], config.friction);
                        }
                    }
                }
                if mf.is_dynamic_a() {
                    let idx = mf.body_a as usize;
                    sum_dv[idx] = add3(sum_dv[idx], sub3(a.linear_velocity, a0.linear_velocity));
                    sum_dw[idx] = add3(sum_dw[idx], sub3(a.angular_velocity, a0.angular_velocity));
                    counts[idx] += 1;
                }
                if mf.is_dynamic_b() {
                    let idx = mf.body_b as usize;
                    sum_dv[idx] = add3(sum_dv[idx], sub3(b.linear_velocity, b0.linear_velocity));
                    sum_dw[idx] = add3(sum_dw[idx], sub3(b.angular_velocity, b0.angular_velocity));
                    counts[idx] += 1;
                }
            }
            for i in 0..n {
                if counts[i] > 0 {
                    let inv = 1.0 / (counts[i] as f32);
                    for k in 0..3 {
                        host.linear_velocity[i].data[k] += sum_dv[i][k] * inv;
                        host.angular_velocity[i].data[k] += sum_dw[i][k] * inv;
                    }
                }
            }
        }
    }

    for i in 0..n {
        if host.flags[i].body_type == BODY_TYPE_DYNAMIC && host.inv_mass_inertia[i].data[0] > 0.0 {
            let pos = [
                host.position[i].data[0],
                host.position[i].data[1],
                host.position[i].data[2],
            ];
            let v = [
                host.linear_velocity[i].data[0],
                host.linear_velocity[i].data[1],
                host.linear_velocity[i].data[2],
            ];
            let w = [
                host.angular_velocity[i].data[0],
                host.angular_velocity[i].data[1],
                host.angular_velocity[i].data[2],
            ];
            let (new_pos, new_q) =
                apply_post_solve_pose(pos, host.orientation[i].data, v, w, v_pred[i], w_pred[i], h);
            host.position[i].data = [new_pos[0], new_pos[1], new_pos[2], 0.0];
            host.orientation[i].data = new_q;
        }
        if clear_forces {
            host.dynamics[i].force_gravity_scale[0] = 0.0;
            host.dynamics[i].force_gravity_scale[1] = 0.0;
            host.dynamics[i].force_gravity_scale[2] = 0.0;
            host.dynamics[i].torque_linear_damping[0] = 0.0;
            host.dynamics[i].torque_linear_damping[1] = 0.0;
            host.dynamics[i].torque_linear_damping[2] = 0.0;
        }
    }

    coloring
}

fn apply_friction_point(
    a: &mut XpbdBodyState,
    b: &mut XpbdBodyState,
    normal: [f32; 3],
    point: [f32; 3],
    lambda_n: f32,
    mu: f32,
) {
    let r_a = sub3(point, a.position);
    let r_b = sub3(point, b.position);
    let wa_w = quat_rotate(a.orientation, a.angular_velocity);
    let wb_w = quat_rotate(b.orientation, b.angular_velocity);
    let v_rel = sub3(
        add3(b.linear_velocity, cross3(wb_w, r_b)),
        add3(a.linear_velocity, cross3(wa_w, r_a)),
    );
    let v_t = sub3(v_rel, scale3(normal, dot3(v_rel, normal)));
    let vt_len = len_sq3(v_t).sqrt();
    if vt_len <= 1.0e-6 {
        return;
    }
    let t_dir = scale3(v_t, 1.0 / vt_len);
    let tau_a = quat_inv_rotate(a.orientation, cross3(r_a, t_dir));
    let tau_b = quat_inv_rotate(b.orientation, cross3(r_b, t_dir));
    let i_tau_a = [
        a.inv_inertia[0] * tau_a[0],
        a.inv_inertia[1] * tau_a[1],
        a.inv_inertia[2] * tau_a[2],
    ];
    let i_tau_b = [
        b.inv_inertia[0] * tau_b[0],
        b.inv_inertia[1] * tau_b[1],
        b.inv_inertia[2] * tau_b[2],
    ];
    let w_t = a.inv_mass + dot3(tau_a, i_tau_a) + b.inv_mass + dot3(tau_b, i_tau_b);
    if w_t <= 1.0e-20 {
        return;
    }
    let jt = (vt_len / w_t).min(mu * lambda_n);
    a.linear_velocity = add3(a.linear_velocity, scale3(t_dir, a.inv_mass * jt));
    a.angular_velocity = add3(a.angular_velocity, scale3(i_tau_a, jt));
    b.linear_velocity = sub3(b.linear_velocity, scale3(t_dir, b.inv_mass * jt));
    b.angular_velocity = sub3(b.angular_velocity, scale3(i_tau_b, jt));
}

fn body_state_from_host(host: &SoaHostBuffers, slot: u32) -> XpbdBodyState {
    let i = slot as usize;
    let is_dyn = host.flags[i].body_type == BODY_TYPE_DYNAMIC && host.inv_mass_inertia[i].data[0] > 0.0;
    let inv = host.inv_mass_inertia[i].data;
    XpbdBodyState {
        position: [
            host.position[i].data[0],
            host.position[i].data[1],
            host.position[i].data[2],
        ],
        orientation: host.orientation[i].data,
        linear_velocity: [
            host.linear_velocity[i].data[0],
            host.linear_velocity[i].data[1],
            host.linear_velocity[i].data[2],
        ],
        angular_velocity: [
            host.angular_velocity[i].data[0],
            host.angular_velocity[i].data[1],
            host.angular_velocity[i].data[2],
        ],
        inv_mass: if is_dyn { inv[0] } else { 0.0 },
        inv_inertia: if is_dyn {
            [inv[1], inv[2], inv[3]]
        } else {
            [0.0; 3]
        },
    }
}

fn write_body_vel_to_host(host: &mut SoaHostBuffers, slot: u32, state: &XpbdBodyState) {
    let i = slot as usize;
    if host.flags[i].body_type == BODY_TYPE_DYNAMIC && host.inv_mass_inertia[i].data[0] > 0.0 {
        host.linear_velocity[i].data = [
            state.linear_velocity[0],
            state.linear_velocity[1],
            state.linear_velocity[2],
            0.0,
        ];
        host.angular_velocity[i].data = [
            state.angular_velocity[0],
            state.angular_velocity[1],
            state.angular_velocity[2],
            0.0,
        ];
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{
        GpuAabb, GpuDynamics, GpuFlags, GpuInvMassInertia, GpuQuat, GpuShapeRecord, GpuSleep, GpuVec4,
        SLEEP_STATE_AWAKE,
    };
    use crate::narrow_solve::{
        DEFAULT_SOLVER_ITERATIONS, MANIFOLD_RECOVERY_SPEED_SHIFT, STACK_HEIGHT_BAND_M,
    };
    use crate::oracle::{IntegrateBodyInput, IntegrateStepParams, integrate_body_oracle};

    fn push_box(host: &mut SoaHostBuffers, pos: [f32; 3], half: [f32; 3]) {
        host.position.push(GpuVec4::from_xyz(pos));
        host.orientation.push(GpuQuat::default());
        host.linear_velocity.push(GpuVec4::default());
        host.angular_velocity.push(GpuVec4::default());
        let m = 1.0_f32;
        let ix = (1.0 / 3.0) * m * (half[1] * half[1] + half[2] * half[2]);
        let iy = (1.0 / 3.0) * m * (half[0] * half[0] + half[2] * half[2]);
        let iz = (1.0 / 3.0) * m * (half[0] * half[0] + half[1] * half[1]);
        host.inv_mass_inertia.push(GpuInvMassInertia {
            data: [1.0 / m, 1.0 / ix, 1.0 / iy, 1.0 / iz],
        });
        host.flags.push(GpuFlags {
            body_type: BODY_TYPE_DYNAMIC,
            shape_kind: SHAPE_KIND_BOX,
            sleep_state: SLEEP_STATE_AWAKE,
            color_hint: 0,
        });
        host.shape
            .push(GpuShapeRecord::box_extents(half[0], half[1], half[2]));
        host.aabb.push(GpuAabb::default());
        host.dynamics.push(GpuDynamics {
            force_gravity_scale: [0.0, 0.0, 0.0, 1.0],
            torque_linear_damping: [0.0; 4],
            angular_damping_extra: [0.0; 4],
        });
        host.sleep.push(GpuSleep::default());
    }

    #[test]
    fn kinematic_recovery_speed_needs_unexplained_overlap() {
        let dt = 1.0 / 60.0;
        let h = dt / 2.0;
        // Overlap that existed before the frame: bounded push.
        assert_eq!(
            kinematic_recovery_speed(0.25, 0.0, 0.0, h, dt),
            KINEMATIC_RECOVERY_MAX_SPEED
        );
        let small = kinematic_recovery_speed(0.03, 0.0, 0.0, h, dt);
        assert!((small - 0.1).abs() < 1.0e-5, "got {small}");
        // A receding obstacle does not hide the overlap.
        assert_eq!(
            kinematic_recovery_speed(0.25, 0.0, 3.0, h, dt),
            KINEMATIC_RECOVERY_MAX_SPEED
        );
        // Resting contact, fast landing, and an obstacle that moved into the body this frame.
        assert_eq!(kinematic_recovery_speed(0.005, 0.0, 0.0, h, dt), 0.0);
        assert_eq!(kinematic_recovery_speed(20.0 * h, -20.0, 0.0, h, dt), 0.0);
        assert_eq!(kinematic_recovery_speed(6.0 * dt, 0.0, -6.0, h, dt), 0.0);
        // No contact depth, no speed.
        assert_eq!(kinematic_recovery_speed(-0.01, 0.0, 0.0, h, dt), 0.0);
    }

    #[test]
    fn recovery_speed_constants_match_the_shaders() {
        let init = include_str!("init_manifolds.wgsl");
        for (name, value) in [
            ("RECOVERY_SLOP", KINEMATIC_RECOVERY_SLOP_M),
            ("RECOVERY_RATE", KINEMATIC_RECOVERY_RATE),
            ("RECOVERY_MAX_SPEED", KINEMATIC_RECOVERY_MAX_SPEED),
        ] {
            let line = format!("const {name}: f32 = {value:?};");
            assert!(init.contains(&line), "init_manifolds.wgsl lacks `{line}`");
        }
        let shift = format!("const RECOVERY_SPEED_SHIFT: u32 = {MANIFOLD_RECOVERY_SPEED_SHIFT}u;");
        for source in [
            init,
            include_str!("solve_color.wgsl"),
            include_str!("solve_jacobi.wgsl"),
        ] {
            assert!(source.contains(&shift), "a solver shader lacks `{shift}`");
        }
    }

    #[test]
    fn cpu_xpbd_two_spheres_separate_and_no_stick() {
        let a = XpbdBodyState {
            position: [-0.45, 0.0, 0.0],
            orientation: [0.0, 0.0, 0.0, 1.0],
            inv_mass: 1.0,
            inv_inertia: [1.0; 3],
            ..XpbdBodyState::default()
        };
        let b = XpbdBodyState {
            position: [0.45, 0.0, 0.0],
            orientation: [0.0, 0.0, 0.0, 1.0],
            inv_mass: 1.0,
            inv_inertia: [1.0; 3],
            ..XpbdBodyState::default()
        };
        let h = 1.0 / 60.0;
        let bias = compute_contact_bias(&a, &b, [1.0, 0.0, 0.0], [0.0; 3], 0.10, h, true);
        let out = solve_contact_point_xpbd(
            &a,
            &b,
            XpbdPointConstraint {
                normal: [1.0, 0.0, 0.0],
                point: [0.0; 3],
                bias,
                compliance: 0.0,
            },
            h,
            0.0,
        );
        assert!(out.lambda > 0.0);
        let (pa, _) = apply_post_solve_pose(
            a.position,
            a.orientation,
            out.dv_a,
            out.dw_a,
            [0.0; 3],
            [0.0; 3],
            h,
        );
        let (pb, _) = apply_post_solve_pose(
            b.position,
            b.orientation,
            out.dv_b,
            out.dw_b,
            [0.0; 3],
            [0.0; 3],
            h,
        );
        let gap = (pb[0] - pa[0]) - 1.0;
        assert!(gap >= -1.0e-6, "gap should be >= 0, got {gap}");

        // No stick: resting contact with separating velocity.
        let b_sep = XpbdBodyState {
            position: [0.5, 0.0, 0.0],
            linear_velocity: [2.0, 0.0, 0.0],
            ..b
        };
        let sep_bias = compute_contact_bias(&a, &b_sep, [1.0, 0.0, 0.0], [0.0; 3], 0.0, h, false);
        let sep_out = solve_contact_point_xpbd(
            &a,
            &b_sep,
            XpbdPointConstraint {
                normal: [1.0, 0.0, 0.0],
                point: [0.0; 3],
                bias: sep_bias,
                compliance: 0.0,
            },
            h,
            0.0,
        );
        assert_eq!(sep_out.lambda, 0.0);
        assert_eq!(sep_out.dv_b, [0.0; 3]);
    }

    #[test]
    fn cpu_coloring_enforces_independence_and_counts_jacobi_overflow() {
        let mut star = Vec::new();
        for other in 1..=12u32 {
            star.push(GpuContactManifold::new(
                0,
                other,
                0,
                [1.0, 0.0, 0.0],
                0.0,
                &[([0.0; 3], 0.01)],
            ));
        }
        let res = color_contacts_oracle(&star, 13, 4);
        assert_eq!(res.colors_used, 4);
        assert_eq!(res.jacobi_count, 8);
        assert_eq!(res.color_counts, vec![1, 1, 1, 1, 8]);
    }

    #[test]
    fn cpu_xpbd_ten_box_stack_holds_rest_band() {
        let mut host = SoaHostBuffers::default();
        for i in 0..10 {
            push_box(&mut host, [0.0, 0.5 + i as f32, 0.0], [0.5, 0.5, 0.5]);
        }
        let floor = GpuStaticPrim::half_space([0.0, 1.0, 0.0], 0.0);
        let dt = 1.0 / 60.0;
        let substeps = 2u32;
        let h = dt / (substeps as f32);
        let int_params = IntegrateStepParams {
            h,
            inv_dt: 1.0 / dt,
            gravity: [0.0, -10.0, 0.0],
            max_linear_speed: 400.0,
        };
        let cfg = SolverConfig {
            iterations: DEFAULT_SOLVER_ITERATIONS,
            ..SolverConfig::default()
        };

        for _frame in 0..120 {
            for _sub in 0..substeps {
                for i in 0..10 {
                    let input = IntegrateBodyInput {
                        position: [
                            host.position[i].data[0],
                            host.position[i].data[1],
                            host.position[i].data[2],
                        ],
                        orientation: host.orientation[i].data,
                        linear_velocity: [
                            host.linear_velocity[i].data[0],
                            host.linear_velocity[i].data[1],
                            host.linear_velocity[i].data[2],
                        ],
                        angular_velocity: [
                            host.angular_velocity[i].data[0],
                            host.angular_velocity[i].data[1],
                            host.angular_velocity[i].data[2],
                        ],
                        inv_mass: host.inv_mass_inertia[i].data[0],
                        inv_inertia_body: [
                            host.inv_mass_inertia[i].data[1],
                            host.inv_mass_inertia[i].data[2],
                            host.inv_mass_inertia[i].data[3],
                        ],
                        body_type: host.flags[i].body_type,
                        sleep_state: host.flags[i].sleep_state,
                        force: [0.0; 3],
                        gravity_scale: 1.0,
                        torque: [0.0; 3],
                        linear_damping: 0.0,
                        angular_damping: 0.0,
                        extra_flags: 0,
                    };
                    let out = integrate_body_oracle(&input, &int_params);
                    host.position[i].data = [out.position[0], out.position[1], out.position[2], 0.0];
                    host.orientation[i].data = out.orientation;
                    host.linear_velocity[i].data = [
                        out.linear_velocity[0],
                        out.linear_velocity[1],
                        out.linear_velocity[2],
                        0.0,
                    ];
                    host.angular_velocity[i].data = [
                        out.angular_velocity[0],
                        out.angular_velocity[1],
                        out.angular_velocity[2],
                        0.0,
                    ];
                }
                let mut manifolds = Vec::new();
                for i in 0..10u32 {
                    if let Some(mf) = narrowphase_static_oracle(&host, i, &floor, 0.0) {
                        manifolds.push(mf);
                    }
                }
                for a in 0..10u32 {
                    for b in (a + 1)..10u32 {
                        if let Some(mf) = narrowphase_pair_oracle(&host, a, b, 0.0) {
                            manifolds.push(mf);
                        }
                    }
                }
                solve_cpu_xpbd_oracle(&mut host, &mut manifolds, h, true, true, cfg);
            }
        }
        for i in 0..10 {
            assert!(
                host.position[i].data[1] >= 0.4,
                "box {i} tunneled floor: y={}",
                host.position[i].data[1]
            );
        }
        let top_y = host.position[9].data[1];
        assert!(
            (top_y - 9.5).abs() <= STACK_HEIGHT_BAND_M,
            "top box drifted outside rest band: y={top_y}, rest=9.5, band={STACK_HEIGHT_BAND_M}"
        );
    }

    fn push_point_mass(host: &mut SoaHostBuffers, pos: [f32; 3], vel: [f32; 3]) {
        host.position.push(GpuVec4::from_xyz(pos));
        host.orientation.push(GpuQuat::default());
        host.linear_velocity.push(GpuVec4::from_xyz(vel));
        host.angular_velocity.push(GpuVec4::default());
        host.inv_mass_inertia.push(GpuInvMassInertia {
            data: [1.0, 0.0, 0.0, 0.0],
        });
        host.flags.push(GpuFlags {
            body_type: BODY_TYPE_DYNAMIC,
            shape_kind: 0,
            sleep_state: SLEEP_STATE_AWAKE,
            color_hint: 0,
        });
        host.shape.push(GpuShapeRecord::sphere(0.5, [0.0; 3]));
        host.aabb.push(GpuAabb::default());
        host.dynamics.push(GpuDynamics {
            force_gravity_scale: [0.0, 0.0, 0.0, 1.0],
            torque_linear_damping: [0.0; 4],
            angular_damping_extra: [0.0; 4],
        });
        host.sleep.push(GpuSleep::default());
    }

    /// `max_gs_colors = 0` puts the only manifold on the Jacobi path. Friction must still
    /// remove tangential speed; a zero coefficient must leave it unchanged.
    #[test]
    fn cpu_jacobi_overflow_applies_coulomb_friction() {
        let h = 1.0 / 60.0;
        let mut manifold = GpuContactManifold::new(0, 1, 0, [0.0, 1.0, 0.0], 0.0, &[([0.0, 0.45, 0.0], 0.1)]);
        manifold.biases[0] = -0.1 / h;

        let run = |friction: f32| {
            let mut host = SoaHostBuffers::default();
            push_point_mass(&mut host, [0.0, 0.0, 0.0], [4.0, 0.0, 0.0]);
            push_point_mass(&mut host, [0.0, 0.9, 0.0], [0.0, 0.0, 0.0]);
            let mut manifolds = vec![manifold];
            let cfg = SolverConfig {
                iterations: 1,
                max_gs_colors: 0,
                compliance: 0.0,
                friction,
                ..SolverConfig::default()
            };
            let coloring = solve_cpu_xpbd_oracle(&mut host, &mut manifolds, h, false, false, cfg);
            assert_eq!(coloring.jacobi_count, 1);
            assert_eq!(coloring.colors_used, 0);
            host.linear_velocity[0].data[0]
        };

        let vx_friction = run(0.5);
        let vx_none = run(0.0);
        assert!(
            (vx_none - 4.0).abs() < 1.0e-5,
            "zero friction changed tangential speed: {vx_none}"
        );
        assert!(
            vx_friction < 3.0,
            "Jacobi overflow left tangential speed {vx_friction} (expected Coulomb damping)"
        );
    }
}
