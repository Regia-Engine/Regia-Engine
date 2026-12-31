// SPDX-License-Identifier: MPL-2.0
// Point-triangle contact and friction gradients for learned cloth (spec 55 section 11.3).
//
// One invocation per listed pair `(point, triangle)`. The same pass serves three pair sets: cloth
// vertex against cloth triangle, cloth vertex against body triangle (flag bit 1), and body vertex
// against cloth triangle (flag bit 0). Body points come from the auxiliary point buffer and take no
// gradient. Within the contact distance `d_hat` the pass adds `-k (d_hat - d) n` with weights
// (1, -u, -v, -w), and the smoothed Coulomb friction gradient for the slip since the substep start.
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
@group(0) @binding(4) var<storage, read> prims: array<vec4<u32>>;
@group(0) @binding(5) var<storage, read> pairs: array<vec2<u32>>;
@group(0) @binding(6) var<storage, read_write> grad_acc: array<atomic<u32>>;
@group(0) @binding(7) var<storage, read_write> status: array<atomic<u32>>;

const FLAG_POINT_IS_BODY: u32 = 1u;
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

const REGION_VERTEX: f32 = 0.0;
const REGION_AB: f32 = 1.0;
const REGION_AC: f32 = 2.0;
const REGION_BC: f32 = 3.0;
const REGION_FACE: f32 = 4.0;

// Barycentric weights (xyz) of the point of triangle (a, b, c) closest to the origin and the
// Voronoi region it lies in (w): Ericson, Real-Time Collision Detection, section 5.1.5.
fn closest_to_origin(a: vec3<f32>, b: vec3<f32>, c: vec3<f32>) -> vec4<f32> {
    let ab = b - a;
    let ac = c - a;
    let d1 = -dot(ab, a);
    let d2 = -dot(ac, a);
    if (d1 <= 0.0 && d2 <= 0.0) {
        return vec4<f32>(1.0, 0.0, 0.0, REGION_VERTEX);
    }
    let d3 = -dot(ab, b);
    let d4 = -dot(ac, b);
    if (d3 >= 0.0 && d4 <= d3) {
        return vec4<f32>(0.0, 1.0, 0.0, REGION_VERTEX);
    }
    let vc = d1 * d4 - d3 * d2;
    if (vc <= 0.0 && d1 >= 0.0 && d3 <= 0.0) {
        let v = d1 / max(d1 - d3, TINY);
        return vec4<f32>(1.0 - v, v, 0.0, REGION_AB);
    }
    let d5 = -dot(ab, c);
    let d6 = -dot(ac, c);
    if (d6 >= 0.0 && d5 <= d6) {
        return vec4<f32>(0.0, 0.0, 1.0, REGION_VERTEX);
    }
    let vb = d5 * d2 - d1 * d6;
    if (vb <= 0.0 && d2 >= 0.0 && d6 <= 0.0) {
        let w = d2 / max(d2 - d6, TINY);
        return vec4<f32>(1.0 - w, 0.0, w, REGION_AC);
    }
    let va = d3 * d6 - d5 * d4;
    if (va <= 0.0 && (d4 - d3) >= 0.0 && (d5 - d6) >= 0.0) {
        let w = (d4 - d3) / max((d4 - d3) + (d5 - d6), TINY);
        return vec4<f32>(0.0, 1.0 - w, w, REGION_BC);
    }
    let denom = 1.0 / max(va + vb + vc, TINY);
    let v = vb * denom;
    let w = vc * denom;
    return vec4<f32>(1.0 - v - w, v, w, REGION_FACE);
}

// `r` without its component along `e`.
fn reject(r: vec3<f32>, e: vec3<f32>) -> vec3<f32> {
    return r - e * (dot(r, e) / max(dot(e, e), TINY));
}

// Vector from the closest point of triangle (a, b, c) to the origin. It is rebuilt from the
// closest feature (the offset to a vertex, to an edge line, or to the face plane) so that rounding
// of the weights cannot tilt it out of the feature's normal space.
fn separation(a: vec3<f32>, b: vec3<f32>, c: vec3<f32>, hit: vec4<f32>) -> vec3<f32> {
    if (hit.w == REGION_FACE) {
        let nrm = cross(b - a, c - a);
        let nn = dot(nrm, nrm);
        if (nn > 0.0) {
            return nrm * (-dot(a, nrm) / nn);
        }
    }
    if (hit.w == REGION_AB) {
        return reject(-a, b - a);
    }
    if (hit.w == REGION_AC) {
        return reject(-a, c - a);
    }
    if (hit.w == REGION_BC) {
        return reject(-b, c - b);
    }
    return -(hit.x * a + hit.y * b + hit.z * c);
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
fn vt_main(@builtin(global_invocation_id) gid: vec3<u32>) {
    let count = min(pairs[0].x, params.counts.y);
    if (gid.x >= count) {
        return;
    }
    let pair = pairs[1u + gid.x];
    let tri = prims[pair.y];
    let point_is_body = (params.counts.w & FLAG_POINT_IS_BODY) != 0u;
    let target_is_body = (params.counts.w & FLAG_TARGET_IS_BODY) != 0u;

    var p: vec3<f32>;
    var p_start: vec3<f32>;
    var point_radius = params.material.z;
    var point_friction = params.material.w;
    var point_layer = 0u;
    if (point_is_body) {
        p = aux[params.bases.y + pair.x].xyz;
        p_start = aux[params.bases.z + pair.x].xyz;
    } else {
        let point_static = contact_static[pair.x];
        p = positions[pair.x].xyz;
        p_start = aux[params.bases.x + pair.x].xyz;
        point_radius = point_static.x;
        point_friction = point_static.y;
        point_layer = u32(point_static.z);
    }

    var a_now: vec3<f32>;
    var b_now: vec3<f32>;
    var c_now: vec3<f32>;
    var a_start: vec3<f32>;
    var b_start: vec3<f32>;
    var c_start: vec3<f32>;
    var target_radius = params.material.z;
    var target_friction = params.material.w;
    var gap = 0.0;
    if (target_is_body) {
        a_now = aux[params.bases.y + tri.x].xyz;
        b_now = aux[params.bases.y + tri.y].xyz;
        c_now = aux[params.bases.y + tri.z].xyz;
        a_start = aux[params.bases.z + tri.x].xyz;
        b_start = aux[params.bases.z + tri.y].xyz;
        c_start = aux[params.bases.z + tri.z].xyz;
    } else {
        let sa = contact_static[tri.x];
        let sb = contact_static[tri.y];
        let sc = contact_static[tri.z];
        a_now = positions[tri.x].xyz;
        b_now = positions[tri.y].xyz;
        c_now = positions[tri.z].xyz;
        a_start = aux[params.bases.x + tri.x].xyz;
        b_start = aux[params.bases.x + tri.y].xyz;
        c_start = aux[params.bases.x + tri.z].xyz;
        target_radius = (sa.x + sb.x + sc.x) / 3.0;
        target_friction = (sa.y + sb.y + sc.y) / 3.0;
        if (!point_is_body && point_layer != tri.w) {
            gap = params.material.y;
        }
    }
    let d_hat = point_radius + target_radius + gap;

    let a = a_now - p;
    let b = b_now - p;
    let c = c_now - p;
    let hit = closest_to_origin(a, b, c);
    let delta = separation(a, b, c, hit);
    let d = length(delta);
    if (d < MIN_DISTANCE || !(d < d_hat)) {
        return;
    }
    let n = delta / d;
    let f_n = params.material.x * (d_hat - d);
    var force = -f_n * n;
    let mu = 0.5 * (point_friction + target_friction);
    if (mu > 0.0) {
        let slip = point_motion(p, p_start) - hit.x * point_motion(a_now, a_start) - hit.y * point_motion(b_now, b_start)
            - hit.z * point_motion(c_now, c_start);
        let tangent = slip - n * dot(n, slip);
        force = force + (mu * f_n * friction_scale(length(tangent), params.friction.x)) * tangent;
    }
    if (!point_is_body) {
        add_grad_vec3(pair.x, force);
    }
    if (!target_is_body) {
        add_grad_vec3(tri.x, -hit.x * force);
        add_grad_vec3(tri.y, -hit.y * force);
        add_grad_vec3(tri.z, -hit.z * force);
    }
}
