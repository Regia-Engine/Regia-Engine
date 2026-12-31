// SPDX-License-Identifier: MPL-2.0
// Edge-edge step truncation for learned cloth (spec 55 section 11.5).
//
// One invocation per listed pair `(edge, edge)`: cloth edge against cloth edge, or cloth edge
// against body edge (flag bit 1). A plane through the midpoint of the two closest points splits
// space in two; the ends of the first edge keep to one side and the ends of the second to the
// other, each by half the contact thickness. A cloth vertex whose proposed step would leave its
// side gets its step fraction lowered to `gamma` times the fraction that reaches the boundary.
// Body edges do not move in this step and take no fraction.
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
@group(0) @binding(5) var<storage, read> cloth_edges: array<vec4<u32>>;
@group(0) @binding(6) var<storage, read> prims: array<vec4<u32>>;
@group(0) @binding(7) var<storage, read> pairs: array<vec2<u32>>;
@group(0) @binding(8) var<storage, read_write> vertex_alpha: array<atomic<u32>>;

const FLAG_TARGET_IS_BODY: u32 = 2u;
// Distances below this have no usable direction: the common normal of the edges stands in.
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

@compute @workgroup_size(64, 1, 1)
fn dat_ee(@builtin(global_invocation_id) gid: vec3<u32>) {
    let count = min(pairs[0].x, params.counts.y);
    if (gid.x >= count) {
        return;
    }
    let pair = pairs[1u + gid.x];
    let first = cloth_edges[pair.x];
    let second = prims[pair.y];
    let target_is_body = (params.counts.w & FLAG_TARGET_IS_BODY) != 0u;

    let a_now = positions[first.x].xyz;
    let b_now = positions[first.y].xyz;
    let a_move = proposal[first.x].xyz - a_now;
    let b_move = proposal[first.y].xyz - b_now;

    var c_now: vec3<f32>;
    var d_now: vec3<f32>;
    var c_ref: vec3<f32>;
    var d_ref: vec3<f32>;
    var c_move = vec3<f32>(0.0);
    var d_move = vec3<f32>(0.0);
    if (target_is_body) {
        c_now = aux[params.bases.x + second.x].xyz;
        d_now = aux[params.bases.x + second.y].xyz;
        c_ref = c_now;
        d_ref = d_now;
    } else {
        c_now = positions[second.x].xyz;
        d_now = positions[second.y].xyz;
        c_ref = x_ref[second.x].xyz;
        d_ref = x_ref[second.y].xyz;
        c_move = proposal[second.x].xyz - c_now;
        d_move = proposal[second.y].xyz - d_now;
    }

    let d1 = b_now - a_now;
    let p2 = c_now - a_now;
    let q2 = d_now - a_now;
    let d2 = q2 - p2;
    let st = closest_parameters(d1, p2, q2);
    let delta = separation(d1, p2, q2, st);
    let d = length(delta);
    var n: vec3<f32>;
    if (d < MIN_DISTANCE) {
        // The edges touch: take their common normal, pointing to the side the first edge was on at
        // the last pair refresh.
        let nrm = cross(d1, d2);
        let nn = dot(nrm, nrm);
        if (!(nn > PARALLEL * dot(d1, d1) * dot(d2, d2)) || !(nn > TINY)) {
            return;
        }
        let a_ref = x_ref[first.x].xyz;
        let b_ref = x_ref[first.y].xyz;
        let was = (a_ref + st.x * (b_ref - a_ref)) - (c_ref + st.y * (d_ref - c_ref));
        let side = dot(was, nrm);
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
    let along_first = dot(d1, n);
    let along_second = dot(d2, n);

    let sa = half_gap - st.x * along_first - pad;
    limit_step(first.x, sa, sa + dot(a_move, n));
    let sb = half_gap + (1.0 - st.x) * along_first - pad;
    limit_step(first.y, sb, sb + dot(b_move, n));
    if (!target_is_body) {
        let sc = half_gap + st.y * along_second - pad;
        limit_step(second.x, sc, sc - dot(c_move, n));
        let sd = half_gap - (1.0 - st.y) * along_second - pad;
        limit_step(second.y, sd, sd - dot(d_move, n));
    }
}
