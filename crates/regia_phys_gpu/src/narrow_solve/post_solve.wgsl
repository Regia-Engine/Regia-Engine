// SPDX-License-Identifier: MPL-2.0
// Tier-1 GPU physics post-solve position/orientation projection and end-of-solve force/torque
// clearing (`docs/specs/146-gpu-physics.md` § 2, § 4 item 4; ADR-15690, ADR-15786).
// Uses 1 uniform + 8 storage buffers + dynamic pass flag uniform, workgroup size 64.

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

struct PassIndexUniform {
    value: u32,
    _pad0: u32,
    _pad1: u32,
    _pad2: u32,
}

struct GpuDynamics {
    force_gravity_scale: vec4<f32>,
    torque_linear_damping: vec4<f32>,
    angular_damping_extra: vec4<f32>,
}

@group(0) @binding(0) var<uniform> params: NarrowSolveUniform;
@group(0) @binding(1) var<storage, read_write> positions: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read_write> orientations: array<vec4<f32>>;
@group(0) @binding(3) var<storage, read> linear_velocities: array<vec4<f32>>;
@group(0) @binding(4) var<storage, read> angular_velocities: array<vec4<f32>>;
@group(0) @binding(5) var<storage, read> prev_linear_vel: array<vec4<f32>>;
@group(0) @binding(6) var<storage, read> prev_angular_vel: array<vec4<f32>>;
@group(0) @binding(7) var<storage, read> flags_buf: array<vec4<u32>>;
@group(0) @binding(8) var<storage, read_write> dynamics: array<GpuDynamics>;
@group(1) @binding(0) var<uniform> clear_flag: PassIndexUniform;

const BODY_TYPE_DYNAMIC: u32 = 0u;
const TINY_SQ: f32 = 1.17549435e-35;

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

fn quat_mul(a: vec4<f32>, b: vec4<f32>) -> vec4<f32> {
    let av = a.xyz;
    let bv = b.xyz;
    let c = cross3(av, bv);
    let vx = (c.x + a.w * bv.x) + b.w * av.x;
    let vy = (c.y + a.w * bv.y) + b.w * av.y;
    let vz = (c.z + a.w * bv.z) + b.w * av.z;
    let s = a.w * b.w - dot(av, bv);
    return vec4<f32>(vx, vy, vz, s);
}

fn quat_normalize(q: vec4<f32>) -> vec4<f32> {
    let l2 = (q.x * q.x + q.y * q.y + q.z * q.z) + q.w * q.w;
    if l2 > TINY_SQ {
        let k = 1.0 / sqrt(l2);
        return vec4<f32>(k * q.x, k * q.y, k * q.z, k * q.w);
    }
    return vec4<f32>(0.0, 0.0, 0.0, 1.0);
}

@compute @workgroup_size(64)
fn post_solve_pose_and_clear(
    @builtin(global_invocation_id) gid: vec3<u32>,
    @builtin(num_workgroups) nwg: vec3<u32>,
) {
    let stride = nwg.x * 64u;
    let do_clear = clear_flag.value != 0u;
    for (var i = gid.x; i < params.body_count; i = i + stride) {
        let f = flags_buf[i];
        if f.x == BODY_TYPE_DYNAMIC {
            let v = linear_velocities[i].xyz;
            let w = angular_velocities[i].xyz;
            let dv = v - prev_linear_vel[i].xyz;
            let dw = w - prev_angular_vel[i].xyz;
            if dv.x != 0.0 || dv.y != 0.0 || dv.z != 0.0 {
                let pos = positions[i].xyz;
                positions[i] = vec4<f32>(pos + dv * params.h, 0.0);
            }
            if dw.x != 0.0 || dw.y != 0.0 || dw.z != 0.0 {
                let q = orientations[i];
                let dw_w = quat_rotate(q, dw);
                let dr = dw_w * params.h;
                let dq = quat_normalize(vec4<f32>(0.5 * dr.x, 0.5 * dr.y, 0.5 * dr.z, 1.0));
                orientations[i] = quat_normalize(quat_mul(dq, q));
            }
        }

        if do_clear {
            let d = dynamics[i];
            dynamics[i].force_gravity_scale = vec4<f32>(0.0, 0.0, 0.0, d.force_gravity_scale.w);
            dynamics[i].torque_linear_damping = vec4<f32>(0.0, 0.0, 0.0, d.torque_linear_damping.w);
        }
    }
}
