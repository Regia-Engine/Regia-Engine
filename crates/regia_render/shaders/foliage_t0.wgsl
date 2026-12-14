// SPDX-License-Identifier: MPL-2.0
// Foliage dynamics T0, the stateless tier (spec 141 § 4.5, ADR-10994): the closed forms a vertex
// stage evaluates with no compute and no per-instance state. CPU mirror (f64 there):
// `regia_render::foliage_dynamics::t0` (`t0_modal`, `pack_t0_modes`, `pack_t0_events`).
//
// Tables (vec4 arrays):
//   modes, 4 vec4 per T0 mode k (k < 4): [omega, zeta, mean_q, 0], [omega_j 0..3], [omega_j 4, amp_j 0..2],
//     [amp_j 3, amp_j 4, 0, 0]
//   events, 5 vec4 per event:
//     gust (kind 0):    [origin.x, origin.z, dir.x, dir.z], [speed, lateral, rise_m, decay_m], [t_spawn_s, 0, 0, 0],
//                       [0, 0, 0, 0], [kind, 0, 0, 0]; the per-mode centre-line force in the fourth vec4
//     impulse (kind 1): [position xyz, radius], [t_s, 0, 0, 0], [0, 0, 0, 0], [J_k per mode], [kind, ...]
//     hand-off (kind 2): [root xyz, 0], [t_s, 0, 0, 0], [qd_k], [q_k], [kind, ...]
// Times are seconds; a host keeps them small (relative to a recent epoch) so f32 phases stay exact enough.

const T0_TAU: f32 = 6.2831855;

fn t0_lowbias32(x0: u32) -> u32 {
    var x = x0;
    x = x ^ (x >> 16u);
    x = x * 0x7feb352du;
    x = x ^ (x >> 15u);
    x = x * 0x846ca68bu;
    x = x ^ (x >> 16u);
    return x;
}

// The plant's phase seed: its root quantized to a millimetre.
fn t0_seed(root: vec3<f32>) -> u32 {
    let q = vec3<i32>(floor(root * 1000.0 + vec3<f32>(0.5)));
    return t0_lowbias32(bitcast<u32>(q.x) ^ t0_lowbias32(bitcast<u32>(q.y) ^ t0_lowbias32(bitcast<u32>(q.z))));
}

fn t0_phase(seed: u32, k: u32, j: u32) -> f32 {
    let h = t0_lowbias32(seed ^ ((k * 5u + j) * 0x9e3779b9u));
    return T0_TAU * (f32(h) / 4294967296.0);
}

// (1 - exp(-x)) / x for x >= 0, accurate near x = 0 without expm1 and finite for all x >= 0.
fn t0_phi1(x: f32) -> f32 {
    if x < 0.05 {
        return 1.0 - x * (0.5 - x * (1.0 / 6.0 - x * (1.0 / 24.0 - x / 120.0)));
    }
    return (1.0 - exp(-x)) / x;
}

// (x - 1 + exp(-x)) / x^2 for x >= 0 (critical damping, lambda >= w).
fn t0_psi2(x: f32) -> f32 {
    if x < 0.25 {
        return 0.5 - x * (1.0 / 6.0 - x * (1.0 / 24.0 - x * (1.0 / 120.0 - x * (1.0 / 720.0 - x / 5040.0))));
    }
    return (x - 1.0 + exp(-x)) / (x * x);
}

// (1 - (1 + x) * exp(-x)) / x^2 for x >= 0 (critical damping, lambda < w).
fn t0_psi2_alt(x: f32) -> f32 {
    if x < 0.25 {
        return 0.5 - x * (1.0 / 3.0 - x * (1.0 / 8.0 - x * (1.0 / 30.0 - x * (1.0 / 144.0 - x * (1.0 / 840.0 - x / 5760.0)))));
    }
    return (1.0 - (1.0 + x) * exp(-x)) / (x * x);
}

// Homogeneous solutions (C(t), S(t)) with C(0)=1, C'(0)=0 and S(0)=0, S'(0)=1 across under-,
// critically and over-damped modes using stable negative real-root exponentials when z > 1.
fn t0_cs(w: f32, z: f32, t: f32) -> vec2<f32> {
    let wz = z * w;
    let disc = 1.0 - z * z;
    if disc > 1e-5 {
        let wd = w * sqrt(disc);
        let e = exp(-wz * t);
        let s = e * sin(wd * t) / wd;
        let c = e * cos(wd * t) + wz * s;
        return vec2<f32>(c, s);
    } else if disc < -1e-5 {
        let rt = sqrt(-disc);
        let wd = w * rt;
        let r1 = -w / (z + rt);
        let e1 = exp(r1 * t);
        let s = t * e1 * t0_phi1(2.0 * wd * t);
        let c = e1 - r1 * s;
        return vec2<f32>(c, s);
    } else {
        let e = exp(-wz * t);
        let s = t * e;
        let c = e * (1.0 + wz * t);
        return vec2<f32>(c, s);
    }
}

fn t0_step(w: f32, z: f32, t: f32) -> f32 {
    if t <= 0.0 { return 0.0; }
    let cs = t0_cs(w, z, t);
    return (1.0 - cs.x) / (w * w);
}

fn t0_impulse(w: f32, z: f32, t: f32) -> f32 {
    if t <= 0.0 { return 0.0; }
    return t0_cs(w, z, t).y;
}

fn t0_ramp(w: f32, z: f32, t: f32) -> f32 {
    if t <= 0.0 { return 0.0; }
    let cs = t0_cs(w, z, t);
    return (t - 2.0 * z / w * (1.0 - cs.x) - cs.y) / (w * w);
}

fn t0_exponential(w: f32, z: f32, t: f32, lambda: f32) -> f32 {
    if t <= 0.0 { return 0.0; }
    let disc = 1.0 - z * z;
    if disc > 1e-5 {
        let cs = t0_cs(w, z, t);
        let denom = w * w - 2.0 * z * w * lambda + lambda * lambda;
        return (exp(-lambda * t) - cs.x + lambda * cs.y) / denom;
    } else if disc < -1e-5 {
        let rt = sqrt(-disc);
        let wd = w * rt;
        let a1 = w / (z + rt);
        let a2 = w * (z + rt);
        let i1 = t * exp(-min(a1, lambda) * t) * t0_phi1(abs(a1 - lambda) * t);
        let i2 = t * exp(-min(a2, lambda) * t) * t0_phi1(abs(a2 - lambda) * t);
        return (i1 - i2) / (2.0 * wd);
    } else {
        let wz = z * w;
        if lambda >= wz {
            return t * t * exp(-wz * t) * t0_psi2((lambda - wz) * t);
        } else {
            return t * t * exp(-lambda * t) * t0_psi2_alt((wz - lambda) * t);
        }
    }
}

fn t0_free(w: f32, z: f32, t: f32, q0: f32, qd0: f32) -> f32 {
    if t < 0.0 { return 0.0; }
    let cs = t0_cs(w, z, t);
    return q0 * cs.x + qd0 * cs.y;
}

// A gust front's force history: a ramp over `rise_s`, then the decay `e^(-(t - rise_s) / decay_s)`.
fn t0_gust(w: f32, z: f32, t: f32, rise_s: f32, decay_s: f32) -> f32 {
    if t <= 0.0 { return 0.0; }
    let tr = max(rise_s, 1e-3);
    let lambda = 1.0 / max(decay_s, 1e-3);
    var out = (t0_ramp(w, z, t) - t0_ramp(w, z, t - tr)) / tr;
    if t > tr {
        out = out + t0_exponential(w, z, t - tr, lambda) - t0_step(w, z, t - tr);
    }
    return out;
}

fn t0_mode_q(modes: ptr<function, array<vec4<f32>, 16>>, k: u32, seed: u32, t: f32) -> f32 {
    let a = (*modes)[4u * k];
    var wj = array<f32, 5>((*modes)[4u * k + 1u].x, (*modes)[4u * k + 1u].y, (*modes)[4u * k + 1u].z, (*modes)[4u * k + 1u].w, (*modes)[4u * k + 2u].x);
    var aj = array<f32, 5>((*modes)[4u * k + 2u].y, (*modes)[4u * k + 2u].z, (*modes)[4u * k + 2u].w, (*modes)[4u * k + 3u].x, (*modes)[4u * k + 3u].y);
    var v = a.z;
    for (var j = 0u; j < 5u; j = j + 1u) {
        v = v + aj[j] * cos(wj[j] * t + t0_phase(seed, k, j));
    }
    return v;
}

// ---- A compute entry that evaluates T0 for test queries (the vertex stage calls the same functions) ----

struct T0Counts {
    // queries, modes, events, 0
    n: vec4<u32>,
};

@group(0) @binding(0) var<uniform> t0_counts: T0Counts;
@group(0) @binding(1) var<storage, read> t0_modes: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read> t0_events: array<vec4<f32>>;
// Per query: [root xyz, t_s].
@group(0) @binding(3) var<storage, read> t0_queries: array<vec4<f32>>;
// Per query: q_k for k < 4.
@group(0) @binding(4) var<storage, read_write> t0_out: array<vec4<f32>>;

@compute @workgroup_size(64)
fn t0_eval(@builtin(global_invocation_id) id: vec3<u32>) {
    let i = id.x;
    if i >= t0_counts.n.x { return; }
    let qr = t0_queries[i];
    let root = qr.xyz;
    let t = qr.w;
    let k0 = min(t0_counts.n.y, 4u);
    var modes: array<vec4<f32>, 16>;
    for (var m = 0u; m < 4u * k0; m = m + 1u) {
        modes[m] = t0_modes[m];
    }
    let seed = t0_seed(root);
    var q = array<f32, 4>(0.0, 0.0, 0.0, 0.0);
    for (var k = 0u; k < k0; k = k + 1u) {
        q[k] = t0_mode_q(&modes, k, seed, t);
    }
    for (var e = 0u; e < t0_counts.n.z; e = e + 1u) {
        let r0 = t0_events[5u * e];
        let r1 = t0_events[5u * e + 1u];
        let r2 = t0_events[5u * e + 2u];
        let r3 = t0_events[5u * e + 3u];
        let kind = u32(t0_events[5u * e + 4u].x);
        var coef = array<f32, 4>(r3.x, r3.y, r3.z, r3.w);
        if kind == 0u {
            let d = vec2<f32>(root.x - r0.x, root.z - r0.y);
            let along = d.x * r0.z + d.y * r0.w;
            let across = d.x * r0.w - d.y * r0.z;
            let lat = across / max(r1.y, 1.0);
            let lateral = exp(-0.5 * lat * lat);
            let speed = max(r1.x, 0.1);
            let t_lead = r2.x + along / speed;
            for (var k = 0u; k < k0; k = k + 1u) {
                let a = modes[4u * k];
                q[k] = q[k] + lateral * coef[k] * t0_gust(a.x, a.y, t - t_lead, r1.z / speed, r1.w / speed);
            }
        } else if kind == 1u {
            let dist = length(root - r0.xyz);
            let r = max(r0.w, 1e-3);
            if dist <= r {
                let weight = 1.0 - dist / r;
                for (var k = 0u; k < k0; k = k + 1u) {
                    let a = modes[4u * k];
                    q[k] = q[k] + weight * coef[k] * t0_impulse(a.x, a.y, t - r1.x);
                }
            }
        } else if kind == 2u {
            if length(root - r0.xyz) < 1e-3 {
                var qd = array<f32, 4>(r2.x, r2.y, r2.z, r2.w);
                for (var k = 0u; k < k0; k = k + 1u) {
                    let a = modes[4u * k];
                    q[k] = q[k] + t0_free(a.x, a.y, t - r1.x, coef[k], qd[k]);
                }
            }
        }
    }
    t0_out[i] = vec4<f32>(q[0], q[1], q[2], q[3]);
}
