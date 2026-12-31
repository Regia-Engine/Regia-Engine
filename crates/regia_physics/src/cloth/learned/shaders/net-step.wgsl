// SPDX-License-Identifier: MPL-2.0
// Proposal stage of one learned cloth solver iteration (spec 55 § 11.2, steps 2 to 4): scales the
// network direction by the candidate log scale, applies the pose constraints (pin, reach sphere,
// stand-off half-space), then truncates the move to the ball around the reference position. The
// candidate goes to `step_out`; the accept stage commits it only when no fault flag is set.

const FLAG_NON_FINITE: u32 = 1u;
const FLAG_EXPLOSION: u32 = 2u;
const FLAG_REFRESH_NEEDED: u32 = 8u;
const NS_FLAGS_ITER: u32 = 4u;
const NS_LOG_SCALE: u32 = 9u;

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

struct NetConstraint {
    reach_standoff: vec4<f32>,
    normal: vec4<f32>,
};

struct NetStepOut {
    x_next: vec4<f32>,
    update: vec4<f32>,
};

@group(0) @binding(0) var<uniform> params: NetParams;
@group(0) @binding(1) var<storage, read> positions: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read> direction: array<vec4<f32>>;
@group(0) @binding(3) var<storage, read> vertex_static: array<VertexStatic>;
@group(0) @binding(4) var<storage, read> vertex_kinematics: array<VertexKinematics>;
@group(0) @binding(5) var<storage, read> anchors: array<NetAnchors>;
@group(0) @binding(6) var<storage, read> constraints: array<NetConstraint>;
@group(0) @binding(7) var<storage, read_write> net_state: array<atomic<u32>>;
@group(0) @binding(8) var<storage, read_write> step_out: array<NetStepOut>;

fn is_non_finite(v: f32) -> bool {
    return (bitcast<u32>(v) & 0x7F800000u) == 0x7F800000u;
}

fn is_non_finite_vec3(v: vec3<f32>) -> bool {
    return is_non_finite(v.x) || is_non_finite(v.y) || is_non_finite(v.z);
}

@compute @workgroup_size(64, 1, 1)
fn solver_step(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i = gid.x;
    if (i >= params.counts.x) {
        return;
    }
    let pinned = vertex_static[i].flags_layer.x != 0u;
    let x = positions[i].xyz;
    let pose = vertex_kinematics[i].pose_target.xyz;
    var update = vec3<f32>(0.0);
    var x_next = pose;
    if (!pinned) {
        let log_scale = vec3<f32>(
            bitcast<f32>(atomicLoad(&net_state[NS_LOG_SCALE])),
            bitcast<f32>(atomicLoad(&net_state[NS_LOG_SCALE + 1u])),
            bitcast<f32>(atomicLoad(&net_state[NS_LOG_SCALE + 2u])));
        update = exp(log_scale) * direction[i].xyz;
        var proposal = x + update;

        // Reach sphere around the pose target; a negative radius disables it.
        let reach = constraints[i].reach_standoff.x;
        if (reach >= 0.0) {
            let offset = proposal - pose;
            let dist = length(offset);
            if (dist > reach) {
                proposal = pose + offset * (reach / dist);
            }
        }
        // Stand-off half-space along the target normal; a negative distance or a zero normal
        // disables it.
        let standoff = constraints[i].reach_standoff.y;
        let normal_raw = constraints[i].normal.xyz;
        let normal_len = length(normal_raw);
        if (standoff >= 0.0 && normal_len > 0.0) {
            let unit = normal_raw / normal_len;
            let depth = dot(proposal - pose, unit) + standoff;
            if (depth < 0.0) {
                proposal = proposal - depth * unit;
            }
        }

        x_next = proposal;
        if (params.scalars2.z != 0.0) {
            // Largest fraction of the move that stays inside the ball around the reference.
            let x_ref = anchors[i].x_ref.xyz;
            let radius = params.scalars1.z;
            let d0 = x - x_ref;
            let delta = proposal - x;
            let qa = dot(delta, delta);
            let qb = dot(d0, delta);
            let qc = dot(d0, d0) - radius * radius;
            var t = 0.0;
            if (qc < 0.0) {
                t = clamp((-qb + sqrt(max(qb * qb - qa * qc, 0.0))) / max(qa, 1e-20), 0.0, 1.0);
            }
            x_next = x + t * delta;
            if (length(x_next - x_ref) >= params.scalars1.w) {
                atomicOr(&net_state[NS_FLAGS_ITER], FLAG_REFRESH_NEEDED);
            }
        }
        if (length(x_next - anchors[i].x_start.xyz) > params.scalars2.x) {
            atomicOr(&net_state[NS_FLAGS_ITER], FLAG_EXPLOSION);
        }
    }
    if (is_non_finite_vec3(x_next) || is_non_finite_vec3(update)) {
        atomicOr(&net_state[NS_FLAGS_ITER], FLAG_NON_FINITE);
    }
    step_out[i].x_next = vec4<f32>(x_next, 0.0);
    step_out[i].update = vec4<f32>(update, 0.0);
}
