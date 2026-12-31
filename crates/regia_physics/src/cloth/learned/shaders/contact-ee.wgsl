// SPDX-License-Identifier: MPL-2.0
// Edge-edge contact and friction gradients for learned cloth (spec 55 section 11.3).
//
// One invocation per listed pair `(edge, edge)`. The first edge is always a cloth edge; the second
// is a cloth edge, or a body edge when flag bit 1 is set. Body points come from the auxiliary point
// buffer and take no gradient. Within the contact distance `d_hat` the pass adds `-k (d_hat - d) n`
// with weights (1 - s, s, -(1 - t), -t), and the smoothed Coulomb friction gradient for the slip
// since the substep start.
//
// `contact_static` holds per cloth vertex: contact radius, friction, layer, pinned.
// The pair buffer holds a header at index 0 (`x` = pair count) followed by the pairs.

struct ContactParams {
    // vertex_count, pair_capacity, unused, flags.
    counts: vec4<u32>,
    // start_base, body_base, body_start_base, unused: offsets into the auxiliary point buffer.
    bases: vec4<u32>,
    // k_contact, layer_gap, body_radius, body_friction.
    material: vec4<f32>,
    // slip epsilon, unused, unused, unused.
    friction: vec4<f32>,
};

@group(0) @binding(0) var<uniform> params: ContactParams;
@group(0) @binding(1) var<storage, read> positions: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read> aux: array<vec4<f32>>;
@group(0) @binding(3) var<storage, read> contact_static: array<vec4<f32>>;
@group(0) @binding(4) var<storage, read> cloth_edges: array<vec4<u32>>;
@group(0) @binding(5) var<storage, read> prims: array<vec4<u32>>;
@group(0) @binding(6) var<storage, read> pairs: array<vec2<u32>>;
@group(0) @binding(7) var<storage, read_write> grad_acc: array<atomic<u32>>;
@group(0) @binding(8) var<storage, read_write> status: array<atomic<u32>>;

const FLAG_TARGET_IS_BODY: u32 = 2u;
// Distances below this have no usable normal.
const MIN_DISTANCE: f32 = 1e-7;
const TINY: f32 = 1e-30;
const FLAG_NON_FINITE: u32 = 1u;
const FLAG_ACCUM_CLAMPED: u32 = 4u;
const Q31_32_CLAMP_MAX: f32 = 1048576.0;

fn is_non_finite(v: f32) -> bool {
    return (bitcast<u32>(v) & 0x7F800000u) == 0x7F800000u;
}

// Adds `v` to the signed Q31.32 fixed-point value held in two atomic words (low, high).
fn add_q31_32(word_base: u32, v: f32) {
    if (is_non_finite(v)) {
        atomicOr(&status[0u], FLAG_NON_FINITE);
        return;
    }
    let abs_v = abs(v);
    if (abs_v > Q31_32_CLAMP_MAX) {
        atomicOr(&status[0u], FLAG_ACCUM_CLAMPED);
    }
    let ax = min(abs_v, Q31_32_CLAMP_MAX);
    let whole = floor(ax);
    let frac = ax - whole;
    let scaled = frac * 65536.0;
    let f_hi = floor(scaled);
    let f_lo = round((scaled - f_hi) * 65536.0);
    let f_hi_u = u32(f_hi);
    let f_lo_u = u32(f_lo);
    let carry_mid = f_lo_u >> 16u;
    let f_lo_masked = f_lo_u & 0xFFFFu;
    let f_hi_total = f_hi_u + carry_mid;
    let carry_hi = f_hi_total >> 16u;
    let lo_u = ((f_hi_total & 0xFFFFu) << 16u) | f_lo_masked;
    let hi_u = u32(whole) + carry_hi;
    let is_neg = v < 0.0;
    let neg_lo = (~lo_u) + 1u;
    let neg_hi = (~hi_u) + select(0u, 1u, neg_lo == 0u);
    let val_lo = select(lo_u, neg_lo, is_neg);
    let val_hi = select(hi_u, neg_hi, is_neg);
    let old_lo = atomicAdd(&grad_acc[word_base], val_lo);
    let carry = select(0u, 1u, (old_lo + val_lo) < old_lo);
    atomicAdd(&grad_acc[word_base + 1u], val_hi + carry);
}

fn add_grad_vec3(v_idx: u32, g: vec3<f32>) {
    let base = v_idx * 6u;
    add_q31_32(base, g.x);
    add_q31_32(base + 2u, g.y);
    add_q31_32(base + 4u, g.z);
}

// `f0'(y) / y` of the smoothed friction potential: finite at zero slip.
fn friction_scale(y: f32, eps: f32) -> f32 {
    if (y < eps) {
        return (2.0 - y / eps) / eps;
    }
    return 1.0 / y;
}

// Squared lengths below this are treated as a point.
const DEGENERATE: f32 = 1e-12;
// Segments whose squared sine is below this are treated as parallel.
const PARALLEL: f32 = 1e-6;

// Parameters (s, t) of the closest points of the segment from the origin to `d1` and the segment
// (p2, q2): Ericson, Real-Time Collision Detection, section 5.1.9.
fn closest_parameters(d1: vec3<f32>, p2: vec3<f32>, q2: vec3<f32>) -> vec2<f32> {
    let d2 = q2 - p2;
    let r = -p2;
    let a = dot(d1, d1);
    let e = dot(d2, d2);
    let f = dot(d2, r);
    if (a <= DEGENERATE && e <= DEGENERATE) {
        return vec2<f32>(0.0, 0.0);
    }
    if (a <= DEGENERATE) {
        return vec2<f32>(0.0, clamp(f / e, 0.0, 1.0));
    }
    let c = dot(d1, r);
    if (e <= DEGENERATE) {
        return vec2<f32>(clamp(-c / a, 0.0, 1.0), 0.0);
    }
    let b = dot(d1, d2);
    let denom = a * e - b * b;
    var s = 0.0;
    if (denom > PARALLEL * a * e) {
        s = clamp((b * f - c * e) / denom, 0.0, 1.0);
    }
    var t = (b * s + f) / e;
    if (t < 0.0) {
        t = 0.0;
        s = clamp(-c / a, 0.0, 1.0);
    } else if (t > 1.0) {
        t = 1.0;
        s = clamp((b - c) / a, 0.0, 1.0);
    }
    return vec2<f32>(s, t);
}

// `r` without its component along `e`.
fn reject(r: vec3<f32>, e: vec3<f32>) -> vec3<f32> {
    return r - e * (dot(r, e) / max(dot(e, e), TINY));
}

// Vector from the closest point of segment (p2, q2) to the closest point of the segment from the
// origin to `d1`. It is rebuilt from the closest features (line to line, end point to line, or end
// point to end point) so that rounding of the parameters cannot tilt it out of their normal space.
fn separation(d1: vec3<f32>, p2: vec3<f32>, q2: vec3<f32>, st: vec2<f32>) -> vec3<f32> {
    let d2 = q2 - p2;
    let s_free = st.x > 0.0 && st.x < 1.0;
    let t_free = st.y > 0.0 && st.y < 1.0;
    var c1 = vec3<f32>(0.0);
    if (st.x >= 1.0) {
        c1 = d1;
    }
    var c2 = p2;
    if (st.y >= 1.0) {
        c2 = q2;
    }
    if (s_free && t_free) {
        let nrm = cross(d1, d2);
        let nn = dot(nrm, nrm);
        if (nn > PARALLEL * dot(d1, d1) * dot(d2, d2)) {
            return nrm * (-dot(p2, nrm) / nn);
        }
        return st.x * d1 - (p2 + st.y * d2);
    }
    if (s_free) {
        return reject(-c2, d1);
    }
    if (t_free) {
        return reject(c1 - p2, d2);
    }
    return c1 - c2;
}

// Compute each displacement before weighting it. Reassociating a difference of world
// positions with a weighted term can round away a substantial fraction of a small slip.
// Checking the sign bit of a zero makes the rounded difference observable as an integer.
fn point_motion(now: vec3<f32>, start: vec3<f32>) -> vec3<f32> {
    let delta = now - start;
    let negative_zero = bitcast<vec3<u32>>(delta) == vec3<u32>(0x80000000u);
    return select(delta, vec3<f32>(0.0), negative_zero);
}

@compute @workgroup_size(64, 1, 1)
fn ee_main(@builtin(global_invocation_id) gid: vec3<u32>) {
    let count = min(pairs[0].x, params.counts.y);
    if (gid.x >= count) {
        return;
    }
    let pair = pairs[1u + gid.x];
    let first = cloth_edges[pair.x];
    let second = prims[pair.y];
    let target_is_body = (params.counts.w & FLAG_TARGET_IS_BODY) != 0u;

    let first_a = contact_static[first.x];
    let first_b = contact_static[first.y];
    let a_now = positions[first.x].xyz;
    let b_now = positions[first.y].xyz;
    let a_start = aux[params.bases.x + first.x].xyz;
    let b_start = aux[params.bases.x + first.y].xyz;

    var c_now: vec3<f32>;
    var d_now: vec3<f32>;
    var c_start: vec3<f32>;
    var d_start: vec3<f32>;
    var target_radius = params.material.z;
    var target_friction = params.material.w;
    var gap = 0.0;
    if (target_is_body) {
        c_now = aux[params.bases.y + second.x].xyz;
        d_now = aux[params.bases.y + second.y].xyz;
        c_start = aux[params.bases.z + second.x].xyz;
        d_start = aux[params.bases.z + second.y].xyz;
    } else {
        let second_a = contact_static[second.x];
        let second_b = contact_static[second.y];
        c_now = positions[second.x].xyz;
        d_now = positions[second.y].xyz;
        c_start = aux[params.bases.x + second.x].xyz;
        d_start = aux[params.bases.x + second.y].xyz;
        target_radius = 0.5 * (second_a.x + second_b.x);
        target_friction = 0.5 * (second_a.y + second_b.y);
        if (u32(first_a.z) != u32(second_a.z)) {
            gap = params.material.y;
        }
    }
    let d_hat = 0.5 * (first_a.x + first_b.x) + target_radius + gap;

    let d1 = b_now - a_now;
    let p2 = c_now - a_now;
    let q2 = d_now - a_now;
    let st = closest_parameters(d1, p2, q2);
    let delta = separation(d1, p2, q2, st);
    let d = length(delta);
    if (d < MIN_DISTANCE || !(d < d_hat)) {
        return;
    }
    let n = delta / d;
    let f_n = params.material.x * (d_hat - d);
    var force = -f_n * n;
    let mu = 0.5 * (0.5 * (first_a.y + first_b.y) + target_friction);
    if (mu > 0.0) {
        let slip = (1.0 - st.x) * point_motion(a_now, a_start) + st.x * point_motion(b_now, b_start)
            - (1.0 - st.y) * point_motion(c_now, c_start) - st.y * point_motion(d_now, d_start);
        let tangent = slip - n * dot(n, slip);
        force = force + (mu * f_n * friction_scale(length(tangent), params.friction.x)) * tangent;
    }
    add_grad_vec3(first.x, (1.0 - st.x) * force);
    add_grad_vec3(first.y, st.x * force);
    if (!target_is_body) {
        add_grad_vec3(second.x, -(1.0 - st.y) * force);
        add_grad_vec3(second.y, -st.y * force);
    }
}
