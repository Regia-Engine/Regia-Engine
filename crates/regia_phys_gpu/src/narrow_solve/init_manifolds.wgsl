// SPDX-License-Identifier: MPL-2.0
// Tier-1 GPU physics manifold bias initialization, awake-contact sleep wake flagging, and
// compact 16-byte contact-graph edge extraction (`docs/specs/146-gpu-physics.md` § 2, § 4 items
// 4–5; ADR-15690, ADR-15786, ADR-15829).
// Uses 8 storage buffers, workgroup size 64. Field-only reads/writes avoid touching unused
// manifold points (`p1..p3`) on single-point sphere/capsule contacts.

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
@group(0) @binding(5) var<storage, read_write> flags_buf: array<vec4<u32>>;
@group(0) @binding(6) var<storage, read_write> manifolds: array<GpuContactManifold>;
@group(0) @binding(7) var<storage, read> narrow_meta: array<u32>;
@group(0) @binding(8) var<storage, read_write> color_edges_a: array<vec4<u32>>;

const INVALID_SLOT: u32 = 0xffffffffu;
const MANIFOLD_FLAG_STATIC_B: u32 = 1u;
const MANIFOLD_FLAG_KINEMATIC_B: u32 = 2u;
const MANIFOLD_FLAG_KINEMATIC_A: u32 = 4u;
const SLEEP_FLAG_WAKE_NEIGHBOR: u32 = 2u;

fn cross3(a: vec3<f32>, b: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(
        a.y * b.z - a.z * b.y,
        a.z * b.x - a.x * b.z,
        a.x * b.y - a.y * b.x,
    );
}

fn quat_inv_rotate(q: vec4<f32>, v: vec3<f32>) -> vec3<f32> {
    let qv = q.xyz;
    let s = q.w;
    let t1 = cross3(qv, v);
    let t2 = t1 - s * v;
    let t3 = cross3(qv, t2);
    return v + 2.0 * t3;
}

fn point_bias(
    pt_pen: vec4<f32>,
    normal: vec3<f32>,
    pos_a: vec3<f32>,
    q_a: vec4<f32>,
    va: vec3<f32>,
    wa: vec3<f32>,
    pos_b: vec3<f32>,
    q_b: vec4<f32>,
    vb: vec3<f32>,
    wb: vec3<f32>,
    is_static_b: bool,
) -> f32 {
    let base = -pt_pen.w * params.inv_h;
    if params.post_integrate == 0u {
        return base;
    }
    let pt = pt_pen.xyz;
    let tau_a = quat_inv_rotate(q_a, cross3(pt - pos_a, normal));
    var v_n_pred = -dot(normal, va) - dot(tau_a, wa);
    if !is_static_b {
        let tau_b = quat_inv_rotate(q_b, cross3(pt - pos_b, normal));
        v_n_pred = v_n_pred + dot(normal, vb) + dot(tau_b, wb);
    }
    return base - v_n_pred;
}

@compute @workgroup_size(64)
fn init_manifolds(
    @builtin(global_invocation_id) gid: vec3<u32>,
    @builtin(num_workgroups) nwg: vec3<u32>,
) {
    let count = narrow_meta[6];
    let stride = nwg.x * 64u;
    for (var idx = gid.x; idx < count; idx = idx + stride) {
        let slot_a = manifolds[idx].body_a;
        let slot_b = manifolds[idx].body_b;
        let pt_count = manifolds[idx].point_count;
        let m_flags = manifolds[idx].flags;
        let is_static_b = (m_flags & MANIFOLD_FLAG_STATIC_B) != 0u || slot_b == INVALID_SLOT;

        let pos_a = positions[slot_a].xyz;
        let q_a = orientations[slot_a];
        let va = linear_velocities[slot_a].xyz;
        let wa = angular_velocities[slot_a].xyz;

        var pos_b = vec3<f32>(0.0);
        var q_b = vec4<f32>(0.0, 0.0, 0.0, 1.0);
        var vb = vec3<f32>(0.0);
        var wb = vec3<f32>(0.0);

        if !is_static_b {
            pos_b = positions[slot_b].xyz;
            q_b = orientations[slot_b];
            vb = linear_velocities[slot_b].xyz;
            wb = angular_velocities[slot_b].xyz;

            // Spec 146 § 4 item 5: contact with an awake body wakes a sleeping neighbor.
            let fa = flags_buf[slot_a];
            let fb = flags_buf[slot_b];
            let asleep_a = (fa.z & 1u) != 0u;
            let asleep_b = (fb.z & 1u) != 0u;
            if asleep_a && !asleep_b {
                flags_buf[slot_a].z = fa.z | SLEEP_FLAG_WAKE_NEIGHBOR;
            } else if asleep_b && !asleep_a {
                flags_buf[slot_b].z = fb.z | SLEEP_FLAG_WAKE_NEIGHBOR;
            }
        }

        let n = manifolds[idx].normal_compliance.xyz;
        var biases = vec4<f32>(0.0);
        if pt_count > 0u {
            biases.x = point_bias(manifolds[idx].p0, n, pos_a, q_a, va, wa, pos_b, q_b, vb, wb, is_static_b);
        }
        if pt_count > 1u {
            biases.y = point_bias(manifolds[idx].p1, n, pos_a, q_a, va, wa, pos_b, q_b, vb, wb, is_static_b);
        }
        if pt_count > 2u {
            biases.z = point_bias(manifolds[idx].p2, n, pos_a, q_a, va, wa, pos_b, q_b, vb, wb, is_static_b);
        }
        if pt_count > 3u {
            biases.w = point_bias(manifolds[idx].p3, n, pos_a, q_a, va, wa, pos_b, q_b, vb, wb, is_static_b);
        }

        manifolds[idx].lambdas = vec4<f32>(0.0);
        manifolds[idx].biases = biases;

        let dyn_a_ok = (m_flags & MANIFOLD_FLAG_KINEMATIC_A) == 0u && slot_a < params.body_count;
        let dyn_b_ok = !is_static_b && (m_flags & MANIFOLD_FLAG_KINEMATIC_B) == 0u && slot_b < params.body_count;
        color_edges_a[idx] = vec4<u32>(
            select(INVALID_SLOT, slot_a, dyn_a_ok),
            select(INVALID_SLOT, slot_b, dyn_b_ok),
            idx,
            0u,
        );
    }
}
