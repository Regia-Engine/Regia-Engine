// SPDX-License-Identifier: MPL-2.0
// Tier-1 GPU physics XPBD colored Gauss-Seidel contact solver (`docs/specs/146-gpu-physics.md` § 2,
// § 4 item 4; Macklin, Müller, Chentanez, MIG 2016; Macklin et al., MIG 2019; Fratarcangeli,
// Tibaldo, Pellacini, TOG 2016; ADR-15690, ADR-15786).
//
// Exact XPBD operation order (spec 146 § 2):
//   1. `alpha_tilde = alpha / (dt * dt)` (hard contact `alpha = 0`).
//   2. `w = grad_C . (M^-1 grad_C)` using `inv_mass` and body-frame diagonal `(inv_ixx, inv_iyy, inv_izz)`.
//   3. `delta_lambda = (-C - alpha_tilde * lambda) / (w + alpha_tilde)`.
//   4. Unilateral clamp: if `lambda + delta_lambda < 0`, set `delta_lambda = -lambda` so `lambda >= 0`.
//   5. `lambda = lambda + delta_lambda`, then `delta_v = M^-1 grad_C * delta_lambda` on the two bodies.
//
// Symmetric Gauss-Seidel (`(pass_idx.value >> 5u) & 1u` toggles forward/reverse contact-point
// order across alternating iterations) eliminates directional tilt bias across multi-triangle
// floor seams and 4-point box faces. Coulomb friction runs after the normal loop so all corners
// balance torque before tangential velocities are damped. On integrated substeps, a warm-started
// inelastic velocity projection pass (`vel_only` bit 6, `vel_first` bit 7; Macklin et al., MIG
// 2019 § 3.4) removes artificial position-error bounce (`bias = 0`, `alpha_tilde = 0`, strict
// unilateral `lambda_total >= 0`) while leaving Phase 1 `lambdas` untouched for impulse emission.
//
// Within any color class no two manifolds share a dynamic body; color `k` reads the velocities
// written by color `k - 1`. Static contacts use `inv_mass = 0`, `inv_inertia = 0`. Kinematic bodies
// have `inv_mass = 0`, `inv_inertia = 0` and receive no velocity update.
// Baseline WebGPU limits only: f32/u32, 1 uniform + 7 storage buffers + pass-index uniform,
// workgroup size 64.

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
    frame_dt: f32,
    frame_lo: u32,
    frame_hi: u32,
    max_dyn_pairs: u32,
    max_static_pairs: u32,
    static_node_count: u32,
    _pad0: u32,
}

struct PassIndexUniform {
    value: u32,
    _pad0: u32,
    _pad1: u32,
    _pad2: u32,
}

struct GpuContactManifold {
    body_a: u32,
    body_b: u32,
    point_count: u32,
    flags: u32,
    normal_compliance: vec4<f32>,
    p0: vec4<f32>,
    p1: vec4<f32>,
    p2: vec4<f32>,
    p3: vec4<f32>,
    lambdas: vec4<f32>,
    biases: vec4<f32>,
}

@group(0) @binding(0) var<uniform> params: NarrowSolveUniform;
@group(0) @binding(1) var<storage, read> positions: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read> orientations: array<vec4<f32>>;
@group(0) @binding(3) var<storage, read_write> linear_velocities: array<vec4<f32>>;
@group(0) @binding(4) var<storage, read_write> angular_velocities: array<vec4<f32>>;
@group(0) @binding(5) var<storage, read> inv_mass_inertia: array<vec4<f32>>;
@group(0) @binding(6) var<storage, read_write> manifolds: array<GpuContactManifold>;
@group(0) @binding(7) var<storage, read> color_buf: array<u32>;
@group(1) @binding(0) var<uniform> pass_idx: PassIndexUniform;

const INVALID_SLOT: u32 = 0xffffffffu;
const MANIFOLD_FLAG_STATIC_B: u32 = 1u;
const MANIFOLD_FLAG_KINEMATIC_B: u32 = 2u;
const MANIFOLD_FLAG_KINEMATIC_A: u32 = 4u;

// Manifold flag bits 16..32: recovery speed in mm/s written by `init_manifolds`.
const RECOVERY_SPEED_SHIFT: u32 = 16u;
const RECOVERY_SPEED_UNIT: f32 = 0.001;

const COUNT_BASE: u32 = 0u;
const OFFSET_BASE: u32 = 33u;
const NUM_COLORS_IDX: u32 = 101u;
const INDEX_BASE: u32 = 128u;

var<workgroup> wg_tail_num_colors: u32;
var<workgroup> wg_tail_count: u32;
var<workgroup> wg_tail_offset: u32;

fn cross3(a: vec3<f32>, b: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(
        a.y * b.z - a.z * b.y,
        a.z * b.x - a.x * b.z,
        a.x * b.y - a.y * b.x,
    );
}

fn quat_rotate(q: vec4<f32>, v: vec3<f32>) -> vec3<f32> {
    let qv = q.xyz;
    let s = q.w;
    let t1 = cross3(qv, v);
    let t2 = t1 + s * v;
    let t3 = cross3(qv, t2);
    return v + 2.0 * t3;
}

fn quat_inv_rotate(q: vec4<f32>, v: vec3<f32>) -> vec3<f32> {
    let qv = q.xyz;
    let s = q.w;
    let t1 = cross3(qv, v);
    let t2 = t1 - s * v;
    let t3 = cross3(qv, t2);
    return v + 2.0 * t3;
}

fn quat_to_mat3(q_in: vec4<f32>) -> mat3x3<f32> {
    let q_len = length(q_in);
    let q = select(vec4<f32>(0.0, 0.0, 0.0, 1.0), q_in / q_len, q_len > 1.0e-20);
    let x2 = q.x + q.x;
    let y2 = q.y + q.y;
    let z2 = q.z + q.z;
    let xx = q.x * x2;
    let xy = q.x * y2;
    let xz = q.x * z2;
    let yy = q.y * y2;
    let yz = q.y * z2;
    let zz = q.z * z2;
    let wx = q.w * x2;
    let wy = q.w * y2;
    let wz = q.w * z2;
    return mat3x3<f32>(
        vec3<f32>(1.0 - (yy + zz), xy + wz, xz - wy),
        vec3<f32>(xy - wz, 1.0 - (xx + zz), yz + wx),
        vec3<f32>(xz + wy, yz - wx, 1.0 - (xx + yy)),
    );
}

fn solve_one_manifold(m_idx: u32, reverse: bool, vel_only: bool, vel_first: bool, inv_h2: f32) {
    let pt_count = min(manifolds[m_idx].point_count, 4u);
    if pt_count == 0u {
        return;
    }

    let slot_a = manifolds[m_idx].body_a;
    let slot_b = manifolds[m_idx].body_b;
    let m_flags = manifolds[m_idx].flags;
    let is_static_b = (m_flags & MANIFOLD_FLAG_STATIC_B) != 0u || slot_b == INVALID_SLOT;
    let dyn_a = (m_flags & MANIFOLD_FLAG_KINEMATIC_A) == 0u;
    let dyn_b = !is_static_b && ((m_flags & MANIFOLD_FLAG_KINEMATIC_B) == 0u);

    let pos_a = positions[slot_a].xyz;
    let q_a = orientations[slot_a];
    var va = linear_velocities[slot_a].xyz;
    var wa = angular_velocities[slot_a].xyz;
    let inv_a_raw = inv_mass_inertia[slot_a];
    let mov_a = dyn_a && inv_a_raw.x > 0.0;
    let inv_m_a = select(0.0, inv_a_raw.x, mov_a);
    let inv_i_a = select(vec3<f32>(0.0), inv_a_raw.yzw, mov_a);

    var pos_b = vec3<f32>(0.0);
    var q_b = vec4<f32>(0.0, 0.0, 0.0, 1.0);
    var vb = vec3<f32>(0.0);
    var wb = vec3<f32>(0.0);
    var inv_m_b = 0.0;
    var inv_i_b = vec3<f32>(0.0);
    var mov_b = false;

    if !is_static_b {
        pos_b = positions[slot_b].xyz;
        q_b = orientations[slot_b];
        vb = linear_velocities[slot_b].xyz;
        wb = angular_velocities[slot_b].xyz;
        if dyn_b {
            let inv_b_raw = inv_mass_inertia[slot_b];
            if inv_b_raw.x > 0.0 {
                mov_b = true;
                inv_m_b = inv_b_raw.x;
                inv_i_b = inv_b_raw.yzw;
            }
        }
    }

    let nc = manifolds[m_idx].normal_compliance;
    let n = nc.xyz;
    // Step 1: alpha_tilde = alpha / (dt * dt) (velocity projection pass uses hard e=0 contact).
    let alpha_tilde = select(nc.w * inv_h2, 0.0, vel_only);
    // Velocity projection target: zero normal velocity, or the bounded recovery speed out of an
    // overlap with a kinematic body.
    let vel_bias = -f32(m_flags >> RECOVERY_SPEED_SHIFT) * RECOVERY_SPEED_UNIT;

    if pt_count == 1u {
        // Fast path for single-point contacts (spheres, capsules): avoids loading p1..p3.
        let pt = manifolds[m_idx].p0.xyz;
        var lam_prev = 0.0;
        var bias_val = 0.0;
        if vel_only {
            bias_val = vel_bias;
            if vel_first {
                lam_prev = manifolds[m_idx].lambdas.x;
            } else {
                lam_prev = manifolds[m_idx].biases.x;
            }
        } else {
            lam_prev = manifolds[m_idx].lambdas.x;
            bias_val = manifolds[m_idx].biases.x;
        }

        let r_a = pt - pos_a;
        let tau_a = quat_inv_rotate(q_a, cross3(r_a, n));
        let inv_i_tau_a = inv_i_a * tau_a;
        var w = inv_m_a + dot(tau_a, inv_i_tau_a);

        var tau_b = vec3<f32>(0.0);
        var inv_i_tau_b = vec3<f32>(0.0);
        if !is_static_b {
            let r_b = pt - pos_b;
            tau_b = quat_inv_rotate(q_b, cross3(r_b, n));
            inv_i_tau_b = inv_i_b * tau_b;
            // Step 2: w = grad_C . (M^-1 grad_C)
            w = w + inv_m_b + dot(tau_b, inv_i_tau_b);
        }

        let denom = w + alpha_tilde;
        var lam_new = lam_prev;
        if denom > 1.0e-20 {
            // Step 3: delta_lambda = (-C - alpha_tilde * lambda) / (w + alpha_tilde)
            let v_n = dot(n, vb - va) + dot(tau_b, wb) - dot(tau_a, wa);
            let c_val = bias_val + v_n;
            var d_lam = (-c_val - alpha_tilde * lam_prev) / denom;
            // Step 4: unilateral clamp so lambda stays >= 0
            if lam_prev + d_lam < 0.0 {
                d_lam = -lam_prev;
            }
            // Step 5: lambda = lambda + delta_lambda, delta_v = M^-1 grad_C * delta_lambda
            lam_new = lam_prev + d_lam;
            va = va - n * (inv_m_a * d_lam);
            wa = wa - inv_i_tau_a * d_lam;
            vb = vb + n * (inv_m_b * d_lam);
            wb = wb + inv_i_tau_b * d_lam;
        }
        if vel_only {
            manifolds[m_idx].biases.x = lam_new;
        } else {
            manifolds[m_idx].lambdas.x = lam_new;
        }

        if params.friction > 0.0 && lam_new > 0.0 {
            let wa_zero = wa.x == 0.0 && wa.y == 0.0 && wa.z == 0.0;
            let vp_a = select(va + cross3(quat_rotate(q_a, wa), r_a), va, wa_zero);
            var vp_b = vec3<f32>(0.0);
            var r_b = vec3<f32>(0.0);
            if !is_static_b {
                r_b = pt - pos_b;
                let wb_zero = wb.x == 0.0 && wb.y == 0.0 && wb.z == 0.0;
                vp_b = select(vb + cross3(quat_rotate(q_b, wb), r_b), vb, wb_zero);
            }
            let v_rel = vp_b - vp_a;
            let v_t = v_rel - n * dot(v_rel, n);
            let vt_len = length(v_t);
            if vt_len > 1.0e-6 {
                let t_dir = v_t / vt_len;
                let tau_ta = quat_inv_rotate(q_a, cross3(r_a, t_dir));
                let it_ta = inv_i_a * tau_ta;
                var w_t = inv_m_a + dot(tau_ta, it_ta);
                var it_tb = vec3<f32>(0.0);
                if !is_static_b {
                    let tau_tb = quat_inv_rotate(q_b, cross3(r_b, t_dir));
                    it_tb = inv_i_b * tau_tb;
                    w_t = w_t + inv_m_b + dot(tau_tb, it_tb);
                }
                if w_t > 1.0e-20 {
                    let jt = min(vt_len / w_t, params.friction * lam_new);
                    va = va + t_dir * (inv_m_a * jt);
                    wa = wa + it_ta * jt;
                    vb = vb - t_dir * (inv_m_b * jt);
                    wb = wb - it_tb * jt;
                }
            }
        }
    } else {
        // Multi-point face manifolds (2..=4 points): build 3x3 rotation matrices once per manifold.
        let r_mat_a = quat_to_mat3(q_a);
        var r_mat_b = mat3x3<f32>(
            vec3<f32>(1.0, 0.0, 0.0),
            vec3<f32>(0.0, 1.0, 0.0),
            vec3<f32>(0.0, 0.0, 1.0),
        );
        if !is_static_b {
            r_mat_b = quat_to_mat3(q_b);
        }

        var pts: array<vec4<f32>, 4>;
        pts[0] = manifolds[m_idx].p0;
        pts[1] = manifolds[m_idx].p1;
        if pt_count > 2u {
            pts[2] = manifolds[m_idx].p2;
        }
        if pt_count > 3u {
            pts[3] = manifolds[m_idx].p3;
        }
        var lams = array<f32, 4>(0.0, 0.0, 0.0, 0.0);
        var bias_arr = array<f32, 4>(0.0, 0.0, 0.0, 0.0);
        if vel_only {
            let prev_v = select(manifolds[m_idx].biases, manifolds[m_idx].lambdas, vel_first);
            lams = array<f32, 4>(prev_v.x, prev_v.y, prev_v.z, prev_v.w);
            bias_arr = array<f32, 4>(vel_bias, vel_bias, vel_bias, vel_bias);
        } else {
            let lam_vec = manifolds[m_idx].lambdas;
            let bias_vec = manifolds[m_idx].biases;
            lams = array<f32, 4>(lam_vec.x, lam_vec.y, lam_vec.z, lam_vec.w);
            bias_arr = array<f32, 4>(bias_vec.x, bias_vec.y, bias_vec.z, bias_vec.w);
        }

        // Pass 1: solve all normal constraints before friction so face corners balance torque.
        for (var k = 0u; k < pt_count; k = k + 1u) {
            let j = select(k, pt_count - 1u - k, reverse);
            let pt = pts[j].xyz;
            let r_a = pt - pos_a;
            let tau_a = cross3(r_a, n) * r_mat_a;
            let inv_i_tau_a = inv_i_a * tau_a;
            var w = inv_m_a + dot(tau_a, inv_i_tau_a);

            var tau_b = vec3<f32>(0.0);
            var inv_i_tau_b = vec3<f32>(0.0);
            if !is_static_b {
                let r_b = pt - pos_b;
                tau_b = cross3(r_b, n) * r_mat_b;
                inv_i_tau_b = inv_i_b * tau_b;
                // Step 2: w = grad_C . (M^-1 grad_C)
                w = w + inv_m_b + dot(tau_b, inv_i_tau_b);
            }

            let denom = w + alpha_tilde;
            if denom <= 1.0e-20 {
                continue;
            }

            // Step 3: delta_lambda = (-C - alpha_tilde * lambda) / (w + alpha_tilde)
            let v_n = dot(n, vb - va) + dot(tau_b, wb) - dot(tau_a, wa);
            let c_val = bias_arr[j] + v_n;
            let lam_prev = lams[j];
            var d_lam = (-c_val - alpha_tilde * lam_prev) / denom;

            // Step 4: unilateral clamp so lambda stays >= 0
            if lam_prev + d_lam < 0.0 {
                d_lam = -lam_prev;
            }

            // Step 5: lambda = lambda + delta_lambda, delta_v = M^-1 grad_C * delta_lambda
            lams[j] = lam_prev + d_lam;
            va = va - n * (inv_m_a * d_lam);
            wa = wa - inv_i_tau_a * d_lam;
            vb = vb + n * (inv_m_b * d_lam);
            wb = wb + inv_i_tau_b * d_lam;
        }

        // Pass 2: post-normal Coulomb friction on torque-balanced body velocities.
        if params.friction > 0.0 {
            for (var k = 0u; k < pt_count; k = k + 1u) {
                let j = select(k, pt_count - 1u - k, reverse);
                let lam_n = lams[j];
                if lam_n <= 0.0 {
                    continue;
                }
                let pt = pts[j].xyz;
                let r_a = pt - pos_a;
                let wa_w = r_mat_a * wa;
                let vp_a = va + cross3(wa_w, r_a);
                var vp_b = vec3<f32>(0.0);
                var r_b = vec3<f32>(0.0);
                if !is_static_b {
                    r_b = pt - pos_b;
                    let wb_w = r_mat_b * wb;
                    vp_b = vb + cross3(wb_w, r_b);
                }
                let v_rel = vp_b - vp_a;
                let v_t = v_rel - n * dot(v_rel, n);
                let vt_len = length(v_t);
                if vt_len > 1.0e-6 {
                    let t_dir = v_t / vt_len;
                    let tau_ta = cross3(r_a, t_dir) * r_mat_a;
                    let it_ta = inv_i_a * tau_ta;
                    var w_t = inv_m_a + dot(tau_ta, it_ta);
                    var it_tb = vec3<f32>(0.0);
                    if !is_static_b {
                        let tau_tb = cross3(r_b, t_dir) * r_mat_b;
                        it_tb = inv_i_b * tau_tb;
                        w_t = w_t + inv_m_b + dot(tau_tb, it_tb);
                    }
                    if w_t > 1.0e-20 {
                        let jt = min(vt_len / w_t, params.friction * lam_n);
                        va = va + t_dir * (inv_m_a * jt);
                        wa = wa + it_ta * jt;
                        vb = vb - t_dir * (inv_m_b * jt);
                        wb = wb - it_tb * jt;
                    }
                }
            }
        }

        if vel_only {
            manifolds[m_idx].biases = vec4<f32>(lams[0], lams[1], lams[2], lams[3]);
        } else {
            manifolds[m_idx].lambdas = vec4<f32>(lams[0], lams[1], lams[2], lams[3]);
        }
    }

    if mov_a {
        linear_velocities[slot_a] = vec4<f32>(va, 0.0);
        angular_velocities[slot_a] = vec4<f32>(wa, 0.0);
    }
    if mov_b {
        linear_velocities[slot_b] = vec4<f32>(vb, 0.0);
        angular_velocities[slot_b] = vec4<f32>(wb, 0.0);
    }
}

@compute @workgroup_size(64)
fn solve_color(
    @builtin(global_invocation_id) gid: vec3<u32>,
    @builtin(num_workgroups) nwg: vec3<u32>,
) {
    let color = pass_idx.value & 31u;
    let reverse = ((pass_idx.value >> 5u) & 1u) != 0u;
    let vel_only = ((pass_idx.value >> 6u) & 1u) != 0u;
    let vel_first = ((pass_idx.value >> 7u) & 1u) != 0u;
    let count = color_buf[COUNT_BASE + color];
    if gid.x >= count {
        return;
    }

    let offset = color_buf[OFFSET_BASE + color];
    let stride = nwg.x * 64u;
    let inv_h2 = 1.0 / (params.h * params.h);

    for (var local_idx = gid.x; local_idx < count; local_idx = local_idx + stride) {
        let m_idx = color_buf[INDEX_BASE + offset + local_idx];
        solve_one_manifold(m_idx, reverse, vel_only, vel_first, inv_h2);
    }
}

// Single-workgroup `(1, 1, 1)` tail solver for sparse/empty colors `start_color..num_colors`.
// Preserves exact forward and reverse Gauss-Seidel color order with a `storageBarrier()` between
// color buckets and skips trailing empty colors past `color_buf[NUM_COLORS_IDX]`.
@compute @workgroup_size(256)
fn solve_color_tail(@builtin(local_invocation_id) lid: vec3<u32>) {
    let start_color = pass_idx.value & 31u;
    let reverse = ((pass_idx.value >> 5u) & 1u) != 0u;
    let vel_only = ((pass_idx.value >> 6u) & 1u) != 0u;
    let vel_first = ((pass_idx.value >> 7u) & 1u) != 0u;

    if lid.x == 0u {
        wg_tail_num_colors = min(color_buf[NUM_COLORS_IDX], params.max_gs_colors);
    }
    let num_colors = workgroupUniformLoad(&wg_tail_num_colors);
    if start_color >= num_colors {
        return;
    }

    let tail_len = num_colors - start_color;
    let inv_h2 = 1.0 / (params.h * params.h);

    for (var step = 0u; step < tail_len; step = step + 1u) {
        let color = select(start_color + step, num_colors - 1u - step, reverse);
        if lid.x == 0u {
            wg_tail_count = color_buf[COUNT_BASE + color];
            wg_tail_offset = color_buf[OFFSET_BASE + color];
        }
        let count = workgroupUniformLoad(&wg_tail_count);
        let offset = workgroupUniformLoad(&wg_tail_offset);
        for (var local_idx = lid.x; local_idx < count; local_idx = local_idx + 256u) {
            let m_idx = color_buf[INDEX_BASE + offset + local_idx];
            solve_one_manifold(m_idx, reverse, vel_only, vel_first, inv_h2);
        }
        storageBarrier();
    }
}
