// SPDX-License-Identifier: MPL-2.0
// Step acceptance for learned cloth (spec 55 section 11.5).
//
// `alpha_reset` sets every vertex's step fraction to 1.0 before the pair passes lower it.
// `apply_main` runs once per vertex after them: it lowers the fraction further against the
// analytic body proxies, moves the vertex by that fraction of its proposed step, clamps the result
// into the ball of `truncation_radius` around the vertex's position at the last pair refresh, and
// raises the refresh flag when the step was cut or the vertex is `refresh_radius` or more from
// that position. A pinned vertex takes its proposed position unchanged.
//
// `contact_static` holds per cloth vertex: contact radius, friction, layer, pinned.

struct DatParams {
    // vertex_count, pair_capacity, unused, flags.
    counts: vec4<u32>,
    // body_base (offset of the body points in the auxiliary point buffer), unused, unused, unused.
    bases: vec4<u32>,
    // gamma, truncation_radius, refresh_radius, contact_thickness.
    limits: vec4<f32>,
};

struct BodyProxy {
    // a.xyz, radius.
    a_radius: vec4<f32>,
    // b.xyz, friction.
    b_friction: vec4<f32>,
    // a at the substep start.
    a_start: vec4<f32>,
    // b at the substep start.
    b_start: vec4<f32>,
};

@group(0) @binding(0) var<uniform> params: DatParams;
@group(0) @binding(1) var<storage, read> positions: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read> proposal: array<vec4<f32>>;
@group(0) @binding(3) var<storage, read> x_ref: array<vec4<f32>>;
@group(0) @binding(4) var<storage, read> contact_static: array<vec4<f32>>;
@group(0) @binding(5) var<storage, read> proxies: array<BodyProxy>;
@group(0) @binding(6) var<storage, read_write> vertex_alpha: array<atomic<u32>>;
@group(0) @binding(7) var<storage, read_write> x_next: array<vec4<f32>>;
@group(0) @binding(8) var<storage, read_write> status: array<atomic<u32>>;

const MAX_BODY_PROXIES: u32 = 64u;
// Squared lengths below this are treated as a point.
const DEGENERATE: f32 = 1e-12;
// Distances below this have no usable direction.
const MIN_DISTANCE: f32 = 1e-7;
const ONE_BITS: u32 = 0x3F800000u;
const FLAG_NON_FINITE: u32 = 1u;
const FLAG_REFRESH_NEEDED: u32 = 8u;

fn is_non_finite(v: f32) -> bool {
    return (bitcast<u32>(v) & 0x7F800000u) == 0x7F800000u;
}

@compute @workgroup_size(64, 1, 1)
fn alpha_reset(@builtin(global_invocation_id) gid: vec3<u32>) {
    if (gid.x >= params.counts.x) {
        return;
    }
    atomicStore(&vertex_alpha[gid.x], ONE_BITS);
}

@compute @workgroup_size(64, 1, 1)
fn apply_main(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i = gid.x;
    if (i >= params.counts.x) {
        return;
    }
    let x = positions[i].xyz;
    let wanted = proposal[i].xyz;
    if (is_non_finite(wanted.x) || is_non_finite(wanted.y) || is_non_finite(wanted.z)) {
        atomicOr(&status[0u], FLAG_NON_FINITE);
        x_next[i] = vec4<f32>(x, 0.0);
        return;
    }
    let full = wanted - x;
    var alpha = bitcast<f32>(atomicLoad(&vertex_alpha[i]));

    for (var k = 0u; k < MAX_BODY_PROXIES; k = k + 1u) {
        let proxy = proxies[k];
        let radius = proxy.a_radius.w;
        if (radius < 0.0) {
            break;
        }
        // Axis relative to the vertex, so the offset keeps full precision.
        let to_a = x - proxy.a_radius.xyz;
        let axis = proxy.b_friction.xyz - proxy.a_radius.xyz;
        let axis_squared = dot(axis, axis);
        var t = 0.0;
        if (axis_squared >= DEGENERATE) {
            t = clamp(dot(to_a, axis) / axis_squared, 0.0, 1.0);
        }
        var away = to_a;
        if (t >= 1.0) {
            away = x - proxy.b_friction.xyz;
        } else if (t > 0.0) {
            away = to_a - axis * (dot(to_a, axis) / axis_squared);
        }
        let dist = length(away);
        let surface_gap = dist - radius;
        if (dist < MIN_DISTANCE || !(surface_gap > 0.0)) {
            continue;
        }
        // The vertex keeps outside the plane that touches the proxy below it.
        let n = away / dist;
        // Room down to half the contact thickness above the surface; none when already closer.
        let pad = min(0.5 * params.limits.w, surface_gap);
        let s_curr = surface_gap - pad;
        let s_next = s_curr + dot(full, n);
        if (s_next < 0.0 && s_next < s_curr) {
            let fraction = params.limits.x * max(s_curr, 0.0) / (s_curr - s_next);
            alpha = min(alpha, abs(clamp(fraction, 0.0, 1.0)));
        }
    }
    atomicStore(&vertex_alpha[i], bitcast<u32>(alpha));

    let reference = x_ref[i].xyz;
    var landed = wanted;
    if (contact_static[i].w < 0.5) {
        var moved = alpha * full;
        var candidate = x + moved;
        if (alpha >= 1.0) {
            moved = full;
            candidate = wanted;
        }
        landed = candidate;
        let from_ref = x - reference;
        let radius = params.limits.y;
        if (length(candidate - reference) > radius) {
            // Largest part of the step that stays inside the ball; none of it when the vertex is
            // already outside.
            let qa = dot(moved, moved);
            let qb = dot(from_ref, moved);
            let qc = dot(from_ref, from_ref) - radius * radius;
            var part = 0.0;
            if (qc < 0.0) {
                part = clamp((-qb + sqrt(max(qb * qb - qa * qc, 0.0))) / max(qa, 1e-20), 0.0, 1.0);
            }
            landed = x + part * moved;
        }
    }
    x_next[i] = vec4<f32>(landed, 0.0);
    if (alpha < 1.0 || !(length(landed - reference) < params.limits.z)) {
        atomicOr(&status[0u], FLAG_REFRESH_NEEDED);
    }
}
