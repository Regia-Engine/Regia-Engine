// SPDX-License-Identifier: MPL-2.0
// Substep end and fault guard of the learned cloth solver (spec 55 §§ 11.2, 11.6). `guard_edges`
// compares every triangle edge with its rest length; `finish_vertices` either derives the damped
// velocity from the accepted positions or, after a fault, snaps the whole garment to its pose
// targets with zero velocity; `finish_global` counts the fault and the substep. A faulted buffer
// is never published: the snap runs in the same submission as the fault.

const FLAG_NON_FINITE: u32 = 1u;
const FLAG_EXPLOSION: u32 = 2u;
const FLAG_FAULT_MASK: u32 = 3u;
const NS_FLAGS_STICKY: u32 = 0u;
const NS_NAN_FAULTS: u32 = 1u;
const NS_EXPLOSION_FAULTS: u32 = 2u;
const NS_STEPS: u32 = 3u;
const NS_LAST_FLAGS: u32 = 20u;

struct NetParams {
    counts: vec4<u32>,
    scalars0: vec4<f32>,
    scalars1: vec4<f32>,
    scalars2: vec4<f32>,
    log_scale_init: vec4<f32>,
};

struct NetAnchors {
    x_start: vec4<f32>,
    x_ref: vec4<f32>,
};

struct VertexKinematics {
    x_inertial: vec4<f32>,
    pose_target: vec4<f32>,
    f_wind: vec4<f32>,
};

struct VertexStatic {
    phys: vec4<f32>,
    flags_layer: vec4<u32>,
};

struct GuardTriangle {
    indices: vec4<u32>,
    rest: vec4<f32>,
};

@group(0) @binding(0) var<uniform> params: NetParams;
@group(0) @binding(1) var<storage, read_write> positions: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read_write> velocities: array<vec4<f32>>;
@group(0) @binding(3) var<storage, read> anchors: array<NetAnchors>;
@group(0) @binding(4) var<storage, read> vertex_kinematics: array<VertexKinematics>;
@group(0) @binding(5) var<storage, read> vertex_static: array<VertexStatic>;
@group(0) @binding(6) var<storage, read> guard_tris: array<GuardTriangle>;
@group(0) @binding(7) var<storage, read_write> net_state: array<atomic<u32>>;

fn is_non_finite(v: f32) -> bool {
    return (bitcast<u32>(v) & 0x7F800000u) == 0x7F800000u;
}

fn is_non_finite_vec3(v: vec3<f32>) -> bool {
    return is_non_finite(v.x) || is_non_finite(v.y) || is_non_finite(v.z);
}

// True when an edge with a positive rest length is longer than the allowed ratio of it.
fn overstretched(len: f32, rest: f32) -> bool {
    return rest > 0.0 && len > params.scalars2.y * rest;
}

@compute @workgroup_size(64, 1, 1)
fn guard_edges(@builtin(global_invocation_id) gid: vec3<u32>) {
    let t = gid.x;
    if (t >= params.counts.z) {
        return;
    }
    let idx = guard_tris[t].indices;
    let rest = guard_tris[t].rest;
    let pa = positions[idx.x].xyz;
    let pb = positions[idx.y].xyz;
    let pc = positions[idx.z].xyz;
    let len_ab = length(pb - pa);
    let len_ac = length(pc - pa);
    let len_bc = length(pc - pb);
    if (is_non_finite(len_ab) || is_non_finite(len_ac) || is_non_finite(len_bc)) {
        atomicOr(&net_state[NS_FLAGS_STICKY], FLAG_NON_FINITE);
        return;
    }
    if (overstretched(len_ab, rest.x) || overstretched(len_ac, rest.y) || overstretched(len_bc, rest.z)) {
        atomicOr(&net_state[NS_FLAGS_STICKY], FLAG_EXPLOSION);
    }
}

@compute @workgroup_size(64, 1, 1)
fn finish_vertices(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i = gid.x;
    if (i >= params.counts.x) {
        return;
    }
    if ((atomicLoad(&net_state[NS_FLAGS_STICKY]) & FLAG_FAULT_MASK) != 0u) {
        positions[i] = vec4<f32>(vertex_kinematics[i].pose_target.xyz, 0.0);
        velocities[i] = vec4<f32>(0.0);
        return;
    }
    var v = vec3<f32>(0.0);
    if (vertex_static[i].flags_layer.x == 0u) {
        v = ((positions[i].xyz - anchors[i].x_start.xyz) / params.scalars0.x) * params.scalars0.y;
        if (dot(v, v) < 1e-24) {
            v = vec3<f32>(0.0);
        }
    }
    velocities[i] = vec4<f32>(v, 0.0);
}

// One invocation does the work.
@compute @workgroup_size(64, 1, 1)
fn finish_global(@builtin(global_invocation_id) gid: vec3<u32>) {
    if (gid.x != 0u) {
        return;
    }
    let sticky = atomicLoad(&net_state[NS_FLAGS_STICKY]);
    if ((sticky & FLAG_NON_FINITE) != 0u) {
        atomicAdd(&net_state[NS_NAN_FAULTS], 1u);
    } else if ((sticky & FLAG_EXPLOSION) != 0u) {
        atomicAdd(&net_state[NS_EXPLOSION_FAULTS], 1u);
    }
    atomicAdd(&net_state[NS_STEPS], 1u);
    atomicStore(&net_state[NS_LAST_FLAGS], sticky);
}
