// SPDX-License-Identifier: MPL-2.0
// Substep start of the learned cloth solver (spec 55 § 11.2): clears the per-substep fault flags
// and optimizer history, adds queued velocity kicks, checks the incoming state, predicts the
// inertial position, snaps pinned vertices to their pose target, and anchors the start and
// truncation reference positions.

const FLAG_NON_FINITE: u32 = 1u;
const FLAG_EXPLOSION: u32 = 2u;
const NS_FLAGS_STICKY: u32 = 0u;
const NS_FLAGS_ITER: u32 = 4u;
const NS_LOG_SCALE: u32 = 9u;
const NS_PREV_LOG_SCALE: u32 = 12u;
const NS_ITERATION: u32 = 16u;

struct NetParams {
    counts: vec4<u32>,
    scalars0: vec4<f32>,
    scalars1: vec4<f32>,
    scalars2: vec4<f32>,
    log_scale_init: vec4<f32>,
};

struct VertexStatic {
    phys: vec4<f32>,
    flags_layer: vec4<u32>,
};

struct VertexKinematics {
    x_inertial: vec4<f32>,
    pose_target: vec4<f32>,
    f_wind: vec4<f32>,
};

struct NetAnchors {
    x_start: vec4<f32>,
    x_ref: vec4<f32>,
};

struct NetHistory {
    prev_grad: vec4<f32>,
    prev_update: vec4<f32>,
};

@group(0) @binding(0) var<uniform> params: NetParams;
@group(0) @binding(1) var<storage, read_write> positions: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read> velocities: array<vec4<f32>>;
@group(0) @binding(3) var<storage, read> vertex_static: array<VertexStatic>;
@group(0) @binding(4) var<storage, read_write> vertex_kinematics: array<VertexKinematics>;
@group(0) @binding(5) var<storage, read_write> anchors: array<NetAnchors>;
@group(0) @binding(6) var<storage, read_write> history: array<NetHistory>;
@group(0) @binding(7) var<storage, read_write> net_state: array<atomic<u32>>;
@group(0) @binding(8) var<storage, read> kicks: array<vec4<f32>>;

fn is_non_finite(v: f32) -> bool {
    return (bitcast<u32>(v) & 0x7F800000u) == 0x7F800000u;
}

fn is_non_finite_vec3(v: vec3<f32>) -> bool {
    return is_non_finite(v.x) || is_non_finite(v.y) || is_non_finite(v.z);
}

// Offset from the pose target to the point the attachment spring pulls to in this substep. Slack
// moves it to the point of the slack ball nearest to the prediction; the implicit damper pulls to
// the start position carried along by the target, with weight `ratio` beside the spring's 1.
fn attachment_offset(
    x_start: vec3<f32>,
    predicted: vec3<f32>,
    pose_target: vec3<f32>,
    target_prev: vec3<f32>,
    slack: f32,
    ratio: f32,
) -> vec3<f32> {
    var spring = vec3<f32>(0.0);
    if (slack > 0.0) {
        let away = predicted - pose_target;
        let reach = length(away);
        if (reach <= slack) {
            spring = away;
        } else {
            spring = away * (slack / reach);
        }
    }
    if (ratio > 0.0) {
        spring = (spring + ratio * (x_start - target_prev)) / (1.0 + ratio);
    }
    return spring;
}

// One invocation does the work.
@compute @workgroup_size(64, 1, 1)
fn begin_global(@builtin(global_invocation_id) gid: vec3<u32>) {
    if (gid.x != 0u) {
        return;
    }
    atomicStore(&net_state[NS_FLAGS_STICKY], 0u);
    atomicStore(&net_state[NS_FLAGS_ITER], 0u);
    atomicStore(&net_state[NS_ITERATION], 0u);
    let start = clamp(params.log_scale_init.xyz, vec3<f32>(params.scalars1.x), vec3<f32>(params.scalars1.y));
    atomicStore(&net_state[NS_LOG_SCALE], bitcast<u32>(start.x));
    atomicStore(&net_state[NS_LOG_SCALE + 1u], bitcast<u32>(start.y));
    atomicStore(&net_state[NS_LOG_SCALE + 2u], bitcast<u32>(start.z));
    atomicStore(&net_state[NS_PREV_LOG_SCALE], bitcast<u32>(start.x));
    atomicStore(&net_state[NS_PREV_LOG_SCALE + 1u], bitcast<u32>(start.y));
    atomicStore(&net_state[NS_PREV_LOG_SCALE + 2u], bitcast<u32>(start.z));
}

@compute @workgroup_size(64, 1, 1)
fn begin_vertices(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i = gid.x;
    if (i >= params.counts.x) {
        return;
    }
    let x = positions[i].xyz;
    // Velocity changes queued since the last substep (impulse over mass) enter here.
    let v = velocities[i].xyz + kicks[i].xyz;
    let pinned = vertex_static[i].flags_layer.x != 0u;
    let dt = params.scalars0.x;
    if (is_non_finite_vec3(x) || is_non_finite_vec3(v)) {
        atomicOr(&net_state[NS_FLAGS_STICKY], FLAG_NON_FINITE);
    }
    // A free vertex whose inertial prediction alone leaves the per-substep displacement bound
    // is an explosion before any iteration runs.
    if (!pinned && dt * length(v) > params.scalars2.x) {
        atomicOr(&net_state[NS_FLAGS_STICKY], FLAG_EXPLOSION);
    }
    let row = vertex_kinematics[i];
    let predicted = x + dt * v;
    let offset = attachment_offset(x, predicted, row.pose_target.xyz, row.x_inertial.xyz, row.x_inertial.w, row.pose_target.w);
    vertex_kinematics[i].x_inertial = vec4<f32>(predicted, offset.x);
    vertex_kinematics[i].pose_target.w = offset.y;
    vertex_kinematics[i].f_wind.w = offset.z;
    var x_now = x;
    if (pinned) {
        x_now = vertex_kinematics[i].pose_target.xyz;
    }
    positions[i] = vec4<f32>(x_now, 0.0);
    anchors[i].x_start = vec4<f32>(x, 0.0);
    anchors[i].x_ref = vec4<f32>(x_now, 0.0);
    history[i].prev_grad = vec4<f32>(0.0);
    history[i].prev_update = vec4<f32>(0.0);
}
