// SPDX-License-Identifier: MPL-2.0
// Point-triangle step truncation for learned cloth (spec 55 section 11.5).
//
// One invocation per listed pair `(point, triangle)`. The same pass serves three pair sets: cloth
// vertex against cloth triangle, cloth vertex against body triangle (flag bit 1), and body vertex
// against cloth triangle (flag bit 0). A plane through the midpoint of the point and its closest
// point on the triangle splits space in two; the point keeps to one side and the triangle's
// vertices to the other, each by half the contact thickness. A cloth vertex whose proposed step
// would leave its side gets its step fraction lowered to `gamma` times the fraction that reaches
// the boundary. Body points do not move in this step and take no fraction.
//
// The pair buffer holds a header at index 0 (`x` = pair count) followed by the pairs.

struct DatParams {
    // vertex_count, pair_capacity, unused, flags.
    counts: vec4<u32>,
    // body_base (offset of the body points in the auxiliary point buffer), unused, unused, unused.
    bases: vec4<u32>,
    // gamma, truncation_radius, refresh_radius, contact_thickness.
    limits: vec4<f32>,
};

@group(0) @binding(0) var<uniform> params: DatParams;
@group(0) @binding(1) var<storage, read> positions: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read> proposal: array<vec4<f32>>;
@group(0) @binding(3) var<storage, read> x_ref: array<vec4<f32>>;
@group(0) @binding(4) var<storage, read> aux: array<vec4<f32>>;
@group(0) @binding(5) var<storage, read> prims: array<vec4<u32>>;
@group(0) @binding(6) var<storage, read> pairs: array<vec2<u32>>;
@group(0) @binding(7) var<storage, read_write> vertex_alpha: array<atomic<u32>>;

const FLAG_POINT_IS_BODY: u32 = 1u;
const FLAG_TARGET_IS_BODY: u32 = 2u;
// Distances below this have no usable direction: the triangle normal stands in.
const MIN_DISTANCE: f32 = 1e-7;
const TINY: f32 = 1e-30;

// Lowers the step fraction of vertex `v` when its step would take it out of its half-space.
// `s_curr` and `s_next` are its signed distances into the half-space before and after the full
// step. Step fractions are positive floats, whose bit patterns order like the values, so an
// unsigned atomic minimum keeps the smallest one.
fn limit_step(v: u32, s_curr: f32, s_next: f32) {
    if (s_next < 0.0 && s_next < s_curr) {
        let fraction = params.limits.x * max(s_curr, 0.0) / (s_curr - s_next);
        let clamped = abs(clamp(fraction, 0.0, 1.0));
        atomicMin(&vertex_alpha[v], bitcast<u32>(clamped));
    }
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

@compute @workgroup_size(64, 1, 1)
fn dat_vt(@builtin(global_invocation_id) gid: vec3<u32>) {
    let count = min(pairs[0].x, params.counts.y);
    if (gid.x >= count) {
        return;
    }
    let pair = pairs[1u + gid.x];
    let tri = prims[pair.y];
    let point_is_body = (params.counts.w & FLAG_POINT_IS_BODY) != 0u;
    let target_is_body = (params.counts.w & FLAG_TARGET_IS_BODY) != 0u;

    var p: vec3<f32>;
    var p_ref: vec3<f32>;
    var p_move = vec3<f32>(0.0);
    if (point_is_body) {
        p = aux[params.bases.x + pair.x].xyz;
        p_ref = p;
    } else {
        p = positions[pair.x].xyz;
        p_ref = x_ref[pair.x].xyz;
        p_move = proposal[pair.x].xyz - p;
    }

    var a_now: vec3<f32>;
    var b_now: vec3<f32>;
    var c_now: vec3<f32>;
    var a_ref: vec3<f32>;
    var b_ref: vec3<f32>;
    var c_ref: vec3<f32>;
    var a_move = vec3<f32>(0.0);
    var b_move = vec3<f32>(0.0);
    var c_move = vec3<f32>(0.0);
    if (target_is_body) {
        a_now = aux[params.bases.x + tri.x].xyz;
        b_now = aux[params.bases.x + tri.y].xyz;
        c_now = aux[params.bases.x + tri.z].xyz;
        a_ref = a_now;
        b_ref = b_now;
        c_ref = c_now;
    } else {
        a_now = positions[tri.x].xyz;
        b_now = positions[tri.y].xyz;
        c_now = positions[tri.z].xyz;
        a_ref = x_ref[tri.x].xyz;
        b_ref = x_ref[tri.y].xyz;
        c_ref = x_ref[tri.z].xyz;
        a_move = proposal[tri.x].xyz - a_now;
        b_move = proposal[tri.y].xyz - b_now;
        c_move = proposal[tri.z].xyz - c_now;
    }

    let a = a_now - p;
    let b = b_now - p;
    let c = c_now - p;
    let hit = closest_to_origin(a, b, c);
    let delta = separation(a, b, c, hit);
    let d = length(delta);
    var n: vec3<f32>;
    if (d < MIN_DISTANCE) {
        // The point lies on the triangle: take the triangle normal, pointing to the side the point
        // was on at the last pair refresh.
        let nrm = cross(b - a, c - a);
        let nn = dot(nrm, nrm);
        if (!(nn > TINY)) {
            return;
        }
        let side = dot(p_ref - (hit.x * a_ref + hit.y * b_ref + hit.z * c_ref), nrm);
        if (side == 0.0) {
            return;
        }
        n = nrm * (sign(side) / sqrt(nn));
    } else {
        n = delta / d;
    }
    let half_gap = 0.5 * d;
    // Half the contact thickness, or half the gap when the pair starts closer than the thickness:
    // such a pair has no room left toward the plane, so it may part but not approach.
    let pad = 0.5 * min(params.limits.w, d);

    if (!point_is_body) {
        let s_curr = half_gap - pad;
        limit_step(pair.x, s_curr, s_curr + dot(p_move, n));
    }
    if (!target_is_body) {
        let sa = -dot(a, n) - half_gap - pad;
        limit_step(tri.x, sa, sa - dot(a_move, n));
        let sb = -dot(b, n) - half_gap - pad;
        limit_step(tri.y, sb, sb - dot(b_move, n));
        let sc = -dot(c, n) - half_gap - pad;
        limit_step(tri.z, sc, sc - dot(c_move, n));
    }
}
