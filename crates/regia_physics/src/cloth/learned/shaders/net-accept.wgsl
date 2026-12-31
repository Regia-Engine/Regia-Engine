// SPDX-License-Identifier: MPL-2.0
// Accept stage of one learned cloth solver iteration (spec 55 § 11.2, step 5). `accept_merge`
// folds the fault flags of the energy passes and of this iteration into the sticky substep word;
// `accept_vertices` commits the candidate positions and the optimizer history while that word is
// clean; `accept_finish` commits the log scale and advances the iteration counter. After a fault
// nothing is committed for the rest of the substep.

const FLAG_FAULT_MASK: u32 = 3u;
const FLAG_ACCUM_CLAMPED: u32 = 4u;
const FLAG_REFRESH_NEEDED: u32 = 8u;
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

struct NetStepOut {
    x_next: vec4<f32>,
    update: vec4<f32>,
};

struct NetHistory {
    prev_grad: vec4<f32>,
    prev_update: vec4<f32>,
};

struct NetAnchors {
    x_start: vec4<f32>,
    x_ref: vec4<f32>,
};

@group(0) @binding(0) var<uniform> params: NetParams;
@group(0) @binding(1) var<storage, read_write> positions: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read> step_out: array<NetStepOut>;
@group(0) @binding(3) var<storage, read> grad: array<vec4<f32>>;
@group(0) @binding(4) var<storage, read_write> history: array<NetHistory>;
@group(0) @binding(5) var<storage, read_write> anchors: array<NetAnchors>;
@group(0) @binding(6) var<storage, read_write> net_state: array<atomic<u32>>;
@group(0) @binding(7) var<storage, read_write> status: array<atomic<u32>>;

// One invocation does the work.
@compute @workgroup_size(64, 1, 1)
fn accept_merge(@builtin(global_invocation_id) gid: vec3<u32>) {
    if (gid.x != 0u) {
        return;
    }
    let raised = atomicLoad(&status[0u]) | atomicLoad(&net_state[NS_FLAGS_ITER]);
    // The first fault of a substep decides its kind: later iterations run on uncommitted state
    // and must not add a second fault flag.
    var keep = FLAG_ACCUM_CLAMPED;
    if ((atomicLoad(&net_state[NS_FLAGS_STICKY]) & FLAG_FAULT_MASK) == 0u) {
        keep = keep | FLAG_FAULT_MASK;
    }
    atomicOr(&net_state[NS_FLAGS_STICKY], raised & keep);
}

@compute @workgroup_size(64, 1, 1)
fn accept_vertices(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i = gid.x;
    if (i >= params.counts.x) {
        return;
    }
    if ((atomicLoad(&net_state[NS_FLAGS_STICKY]) & FLAG_FAULT_MASK) != 0u) {
        return;
    }
    let x_next = step_out[i].x_next.xyz;
    positions[i] = vec4<f32>(x_next, 0.0);
    history[i].prev_grad = vec4<f32>(grad[i].xyz, 0.0);
    history[i].prev_update = vec4<f32>(step_out[i].update.xyz, 0.0);
    let refresh = (atomicLoad(&net_state[NS_FLAGS_ITER]) & FLAG_REFRESH_NEEDED) != 0u;
    if (refresh && atomicLoad(&net_state[NS_ITERATION]) + 1u < params.counts.w) {
        anchors[i].x_ref = vec4<f32>(x_next, 0.0);
    }
}

// One invocation does the work.
@compute @workgroup_size(64, 1, 1)
fn accept_finish(@builtin(global_invocation_id) gid: vec3<u32>) {
    if (gid.x != 0u) {
        return;
    }
    if ((atomicLoad(&net_state[NS_FLAGS_STICKY]) & FLAG_FAULT_MASK) == 0u) {
        atomicStore(&net_state[NS_PREV_LOG_SCALE], atomicLoad(&net_state[NS_LOG_SCALE]));
        atomicStore(&net_state[NS_PREV_LOG_SCALE + 1u], atomicLoad(&net_state[NS_LOG_SCALE + 1u]));
        atomicStore(&net_state[NS_PREV_LOG_SCALE + 2u], atomicLoad(&net_state[NS_LOG_SCALE + 2u]));
    }
    atomicAdd(&net_state[NS_ITERATION], 1u);
}
