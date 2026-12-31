// SPDX-License-Identifier: MPL-2.0
// Tier-1 GPU physics XPBD Jacobi overflow contact solver (`docs/specs/146-gpu-physics.md` § 2,
// § 4 item 4; Macklin, Müller, Chentanez, MIG 2016; Müller et al., JVCIR 2007; ADR-15690, ADR-15786).
//
// Evaluates the exact same XPBD contact operation order as `solve_color.wgsl` on every manifold
// that overflowed `max_gs_colors`:
//   1. `alpha_tilde = alpha / (dt * dt)` (hard contact `alpha = 0`).
//   2. `w = grad_C . (M^-1 grad_C)` with `inv_mass` and body-frame diagonal `(inv_ixx, inv_iyy, inv_izz)`.
//   3. `delta_lambda = (-C - alpha_tilde * lambda) / (w + alpha_tilde)`.
//   4. Unilateral clamp: if `lambda + delta_lambda < 0`, set `delta_lambda = -lambda` so `lambda >= 0`.
//   5. `lambda = lambda + delta_lambda`, accumulate `delta_v = M^-1 grad_C * delta_lambda` via
//      32-bit CAS f32 atomics into `jacobi_accum` so `jacobi_apply` averages across contacts.
//   Post-normal Coulomb friction runs on the updated body velocities before that delta is
//   accumulated, matching `solve_color.wgsl`, so overflow contacts are not frictionless.
//
// Baseline WebGPU limits only: f32/u32, 32-bit atomics (CAS f32 add), 1 uniform + 8 storage
// buffers, workgroup size 64.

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
@group(0) @binding(3) var<storage, read> linear_velocities: array<vec4<f32>>;
@group(0) @binding(4) var<storage, read> angular_velocities: array<vec4<f32>>;
@group(0) @binding(5) var<storage, read> inv_mass_inertia: array<vec4<f32>>;
@group(0) @binding(6) var<storage, read_write> manifolds: array<GpuContactManifold>;
@group(0) @binding(7) var<storage, read> color_buf: array<u32>;
@group(0) @binding(8) var<storage, read_write> jacobi_accum: array<atomic<u32>>;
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
const INDEX_BASE: u32 = 128u;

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

fn atomic_add_f32(index: u32, delta: f32) {
    if delta == 0.0 {
        return;
    }
    var old = atomicLoad(&jacobi_accum[index]);
    loop {
        let next = bitcast<u32>(bitcast<f32>(old) + delta);
        let res = atomicCompareExchangeWeak(&jacobi_accum[index], old, next);
        if res.exchanged {
            break;
        }
        old = res.old_value;
    }
}

fn accum_body(slot: u32, dv: vec3<f32>, dw: vec3<f32>) {
    let base = slot * 8u;
    atomic_add_f32(base + 0u, dv.x);
    atomic_add_f32(base + 1u, dv.y);
    atomic_add_f32(base + 2u, dv.z);
    atomic_add_f32(base + 3u, dw.x);
    atomic_add_f32(base + 4u, dw.y);
    atomic_add_f32(base + 5u, dw.z);
    atomicAdd(&jacobi_accum[base + 6u], 1u);
}

@compute @workgroup_size(128)
fn jacobi_solve(
    @builtin(global_invocation_id) gid: vec3<u32>,
    @builtin(num_workgroups) nwg: vec3<u32>,
) {
    let vel_only = ((pass_idx.value >> 6u) & 1u) != 0u;
    let vel_first = ((pass_idx.value >> 7u) & 1u) != 0u;
    let j_bucket = params.max_gs_colors;
    let count = color_buf[COUNT_BASE + j_bucket];
    if gid.x >= count {
        return;
    }
    let offset = color_buf[OFFSET_BASE + j_bucket];
    let stride = nwg.x * 128u;
    let inv_h2 = 1.0 / (params.h * params.h);

    for (var local_idx = gid.x; local_idx < count; local_idx = local_idx + stride) {
        let m_idx = color_buf[INDEX_BASE + offset + local_idx];
        // `let`: a `var` of a buffer's struct type carries an explicit layout Vulkan forbids in Function
        // storage (VUID-StandaloneSpirv-None-10684, ADR-026).
        let mf = manifolds[m_idx];
        let pt_count = min(mf.point_count, 4u);
        if pt_count == 0u {
            continue;
        }

        let slot_a = mf.body_a;
        let is_static_b = (mf.flags & MANIFOLD_FLAG_STATIC_B) != 0u || mf.body_b == INVALID_SLOT;
        let dyn_a = (mf.flags & MANIFOLD_FLAG_KINEMATIC_A) == 0u;
        let dyn_b = !is_static_b && ((mf.flags & MANIFOLD_FLAG_KINEMATIC_B) == 0u);

        let pos_a = positions[slot_a].xyz;
        let q_a = orientations[slot_a];
        let va0 = linear_velocities[slot_a].xyz;
        let wa0 = angular_velocities[slot_a].xyz;
        var va = va0;
        var wa = wa0;
        let inv_a_raw = inv_mass_inertia[slot_a];
        let mov_a = dyn_a && inv_a_raw.x > 0.0;
        let inv_m_a = select(0.0, inv_a_raw.x, mov_a);
        let inv_i_a = select(vec3<f32>(0.0), inv_a_raw.yzw, mov_a);

        var pos_b = vec3<f32>(0.0);
        var q_b = vec4<f32>(0.0, 0.0, 0.0, 1.0);
        var vb0 = vec3<f32>(0.0);
        var wb0 = vec3<f32>(0.0);
        var vb = vec3<f32>(0.0);
        var wb = vec3<f32>(0.0);
        var inv_m_b = 0.0;
        var inv_i_b = vec3<f32>(0.0);
        var mov_b = false;

        if !is_static_b {
            let slot_b = mf.body_b;
            pos_b = positions[slot_b].xyz;
            q_b = orientations[slot_b];
            vb0 = linear_velocities[slot_b].xyz;
            wb0 = angular_velocities[slot_b].xyz;
            vb = vb0;
            wb = wb0;
            if dyn_b {
                let inv_b_raw = inv_mass_inertia[slot_b];
                if inv_b_raw.x > 0.0 {
                    mov_b = true;
                    inv_m_b = inv_b_raw.x;
                    inv_i_b = inv_b_raw.yzw;
                }
            }
        }

        let n = mf.normal_compliance.xyz;
        let alpha_tilde = select(mf.normal_compliance.w * inv_h2, 0.0, vel_only);

        var pts: array<vec4<f32>, 4>;
        pts[0] = mf.p0;
        pts[1] = mf.p1;
        pts[2] = mf.p2;
        pts[3] = mf.p3;

        var lams = array<f32, 4>(0.0, 0.0, 0.0, 0.0);
        var bias_arr = array<f32, 4>(0.0, 0.0, 0.0, 0.0);
        if vel_only {
            let prev_v = select(mf.biases, mf.lambdas, vel_first);
            lams = array<f32, 4>(prev_v.x, prev_v.y, prev_v.z, prev_v.w);
            let vel_bias = -f32(mf.flags >> RECOVERY_SPEED_SHIFT) * RECOVERY_SPEED_UNIT;
            bias_arr = array<f32, 4>(vel_bias, vel_bias, vel_bias, vel_bias);
        } else {
            lams = array<f32, 4>(mf.lambdas.x, mf.lambdas.y, mf.lambdas.z, mf.lambdas.w);
            bias_arr = array<f32, 4>(mf.biases.x, mf.biases.y, mf.biases.z, mf.biases.w);
        }

        for (var j = 0u; j < pt_count; j = j + 1u) {
            let pt = pts[j].xyz;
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
                w = w + inv_m_b + dot(tau_b, inv_i_tau_b);
            }

            let denom = w + alpha_tilde;
            if denom <= 1.0e-20 {
                continue;
            }

            let v_n = dot(n, vb - va) + dot(tau_b, wb) - dot(tau_a, wa);
            let c_val = bias_arr[j] + v_n;
            let lam_prev = lams[j];
            var d_lam = (-c_val - alpha_tilde * lam_prev) / denom;
            if lam_prev + d_lam < 0.0 {
                d_lam = -lam_prev;
            }
            lams[j] = lam_prev + d_lam;

            va = va - n * (inv_m_a * d_lam);
            wa = wa - inv_i_tau_a * d_lam;
            vb = vb + n * (inv_m_b * d_lam);
            wb = wb + inv_i_tau_b * d_lam;
        }

        // Post-normal Coulomb friction, included in the averaged Jacobi delta.
        if params.friction > 0.0 {
            for (var j = 0u; j < pt_count; j = j + 1u) {
                let lam_n = lams[j];
                if lam_n <= 0.0 {
                    continue;
                }
                let pt = pts[j].xyz;
                let r_a = pt - pos_a;
                let wa_w = quat_rotate(q_a, wa);
                let vp_a = va + cross3(wa_w, r_a);
                var vp_b = vec3<f32>(0.0);
                if !is_static_b {
                    let wb_w = quat_rotate(q_b, wb);
                    vp_b = vb + cross3(wb_w, pt - pos_b);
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
                        let tau_tb = quat_inv_rotate(q_b, cross3(pt - pos_b, t_dir));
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
        if mov_a {
            accum_body(slot_a, va - va0, wa - wa0);
        }
        if mov_b {
            accum_body(mf.body_b, vb - vb0, wb - wb0);
        }
    }
}
