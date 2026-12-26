// SPDX-License-Identifier: MPL-2.0
// Tier-1 GPU physics integrate pass (spec 146 § 4 item 1, ADR-15690).
//
// Baseline WebGPU limits only: f32 and u32, no 64-bit atomics, no subgroups,
// 8 storage buffers + 1 uniform buffer, workgroup size 64.
// Operation order matches `regia_phys_core::solver` (integrate_velocities then
// integrate_positions_range and finalize_body) and `oracle::integrate_body_oracle`.

struct IntegrateParams {
    body_count: u32,
    h: f32,
    inv_dt: f32,
    max_linear_speed: f32,
    gravity: vec4<f32>,
}

struct GpuDynamics {
    force_gravity_scale: vec4<f32>,
    torque_linear_damping: vec4<f32>,
    angular_damping_extra: vec4<f32>,
}

@group(0) @binding(0) var<uniform> params: IntegrateParams;
@group(0) @binding(1) var<storage, read_write> positions: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read_write> orientations: array<vec4<f32>>;
@group(0) @binding(3) var<storage, read_write> linear_velocities: array<vec4<f32>>;
@group(0) @binding(4) var<storage, read_write> angular_velocities: array<vec4<f32>>;
@group(0) @binding(5) var<storage, read> inv_mass_inertia: array<vec4<f32>>;
@group(0) @binding(6) var<storage, read> flags: array<vec4<u32>>;
@group(0) @binding(7) var<storage, read> dynamics: array<GpuDynamics>;
@group(0) @binding(8) var<storage, read_write> move_counts: array<u32>;

const MAX_ROTATION: f32 = 0.7853981633974483;
const TINY_SQ: f32 = 1.17549435e-35;

fn mask_axes(v: vec3<f32>, mask: u32) -> vec3<f32> {
    return vec3<f32>(
        select(v.x, 0.0, (mask & 1u) != 0u),
        select(v.y, 0.0, (mask & 2u) != 0u),
        select(v.z, 0.0, (mask & 4u) != 0u),
    );
}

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
    let t2 = vec3<f32>(t1.x + s * v.x, t1.y + s * v.y, t1.z + s * v.z);
    let t3 = cross3(qv, t2);
    return vec3<f32>(v.x + 2.0 * t3.x, v.y + 2.0 * t3.y, v.z + 2.0 * t3.z);
}

fn quat_inv_rotate(q: vec4<f32>, v: vec3<f32>) -> vec3<f32> {
    let qv = q.xyz;
    let s = q.w;
    let t1 = cross3(qv, v);
    let t2 = vec3<f32>(t1.x - s * v.x, t1.y - s * v.y, t1.z - s * v.z);
    let t3 = cross3(qv, t2);
    return vec3<f32>(v.x + 2.0 * t3.x, v.y + 2.0 * t3.y, v.z + 2.0 * t3.z);
}

fn quat_mul(a: vec4<f32>, b: vec4<f32>) -> vec4<f32> {
    let av = a.xyz;
    let bv = b.xyz;
    let c = cross3(av, bv);
    let vx = (c.x + a.w * bv.x) + b.w * av.x;
    let vy = (c.y + a.w * bv.y) + b.w * av.y;
    let vz = (c.z + a.w * bv.z) + b.w * av.z;
    let s = a.w * b.w - (av.x * bv.x + av.y * bv.y + av.z * bv.z);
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
fn integrate(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i = gid.x;
    if i >= params.body_count {
        return;
    }

    let f = flags[i];
    let inv = inv_mass_inertia[i];
    let inv_mass = inv.x;
    let asleep = (f.z & 1u) != 0u;
    let waking = (f.z & 6u) != 0u;
    if f.x != 0u || inv_mass <= 0.0 || (asleep && !waking) {
        return;
    }

    let pos = positions[i].xyz;
    let q = orientations[i];
    var v = linear_velocities[i].xyz;
    var w = angular_velocities[i].xyz;
    let d = dynamics[i];

    let h = params.h;
    let linear_damping_rate = d.torque_linear_damping.w;
    let angular_damping_rate = d.angular_damping_extra.x;
    let extra_flags = bitcast<u32>(d.angular_damping_extra.y);

    let linear_damping = select(1.0 / (1.0 + h * linear_damping_rate), 1.0, linear_damping_rate == 0.0);
    let angular_damping = select(1.0 / (1.0 + h * angular_damping_rate), 1.0, angular_damping_rate == 0.0);
    let gravity_scale = select(0.0, d.force_gravity_scale.w, inv_mass > 0.0);

    let s_force = h * inv_mass;
    let s_grav = h * gravity_scale;
    let force = d.force_gravity_scale.xyz;
    let g = params.gravity.xyz;
    var dv = vec3<f32>(
        s_force * force.x + s_grav * g.x,
        s_force * force.y + s_grav * g.y,
        s_force * force.z + s_grav * g.z,
    );
    let locks = (extra_flags >> 2u) & 0x3fu;
    if (locks & 7u) != 0u {
        dv = mask_axes(dv, locks & 7u);
    }

    let torque_body = quat_inv_rotate(q, d.torque_linear_damping.xyz);
    let inv_i = inv.yzw;
    let dw = vec3<f32>(
        h * (inv_i.x * torque_body.x),
        h * (inv_i.y * torque_body.y),
        h * (inv_i.z * torque_body.z),
    );

    v = vec3<f32>(
        dv.x + linear_damping * v.x,
        dv.y + linear_damping * v.y,
        dv.z + linear_damping * v.z,
    );
    w = vec3<f32>(
        dw.x + angular_damping * w.x,
        dw.y + angular_damping * w.y,
        dw.z + angular_damping * w.z,
    );
    if locks != 0u {
        v = mask_axes(v, locks & 7u);
        w = mask_axes(w, (locks >> 3u) & 7u);
    }

    let max_linear_speed = params.max_linear_speed;
    let max_linear_speed_sq = max_linear_speed * max_linear_speed;
    let v2 = v.x * v.x + v.y * v.y + v.z * v.z;
    if v2 > max_linear_speed_sq {
        let scale_v = max_linear_speed / sqrt(v2);
        v = vec3<f32>(scale_v * v.x, scale_v * v.y, scale_v * v.z);
    }

    let max_angular_speed = MAX_ROTATION * params.inv_dt;
    let max_angular_speed_sq = max_angular_speed * max_angular_speed;
    let allow_fast_rotation = (extra_flags & 1u) != 0u;
    let w2 = w.x * w.x + w.y * w.y + w.z * w.z;
    if w2 > max_angular_speed_sq && !allow_fast_rotation {
        let scale_w = max_angular_speed / sqrt(w2);
        w = vec3<f32>(scale_w * w.x, scale_w * w.y, scale_w * w.z);
    }

    let dp = vec3<f32>(h * v.x, h * v.y, h * v.z);
    let pos_new = vec3<f32>(pos.x + dp.x, pos.y + dp.y, pos.z + dp.z);

    let w_world = quat_rotate(q, w);
    let dr = vec3<f32>(h * w_world.x, h * w_world.y, h * w_world.z);
    let dq = quat_normalize(vec4<f32>(0.5 * dr.x, 0.5 * dr.y, 0.5 * dr.z, 1.0));
    let q_new = quat_normalize(quat_mul(dq, q));

    positions[i] = vec4<f32>(pos_new, 0.0);
    orientations[i] = q_new;
    linear_velocities[i] = vec4<f32>(v, 0.0);
    angular_velocities[i] = vec4<f32>(w, 0.0);
    move_counts[i] = move_counts[i] + 1u;
}
