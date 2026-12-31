// SPDX-License-Identifier: MPL-2.0
// Contact and friction gradients of cloth vertices against analytic body proxies (spec 55
// section 11.3).
//
// One invocation per cloth vertex, which tests every active proxy directly. A proxy is a capsule
// around the segment (a, b); a sphere has `a == b`. The proxy list ends at the first negative
// radius. Within the vertex's contact radius of the proxy surface the pass adds `-k (d_hat - d) n`
// and the smoothed Coulomb friction gradient for the slip against the proxy since the substep start.
//
// `contact_static` holds per cloth vertex: contact radius, friction, layer, pinned.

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

@group(0) @binding(0) var<uniform> params: ContactParams;
@group(0) @binding(1) var<storage, read> positions: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read> aux: array<vec4<f32>>;
@group(0) @binding(3) var<storage, read> contact_static: array<vec4<f32>>;
@group(0) @binding(4) var<storage, read> proxies: array<BodyProxy>;
@group(0) @binding(5) var<storage, read_write> grad_acc: array<atomic<u32>>;
@group(0) @binding(6) var<storage, read_write> status: array<atomic<u32>>;

const MAX_BODY_PROXIES: u32 = 64u;
// Squared axis lengths below this make the proxy a sphere.
const DEGENERATE: f32 = 1e-12;
// Distances below this have no usable normal.
const MIN_DISTANCE: f32 = 1e-7;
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

// Compute each displacement before weighting it. Reassociating a difference of world
// positions with a weighted term can round away a substantial fraction of a small slip.
// Checking the sign bit of a zero makes the rounded difference observable as an integer.
fn point_motion(now: vec3<f32>, start: vec3<f32>) -> vec3<f32> {
    let delta = now - start;
    let negative_zero = bitcast<vec3<u32>>(delta) == vec3<u32>(0x80000000u);
    return select(delta, vec3<f32>(0.0), negative_zero);
}

@compute @workgroup_size(64, 1, 1)
fn proxy_main(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i = gid.x;
    if (i >= params.counts.x) {
        return;
    }
    let x = positions[i].xyz;
    let x_start = aux[params.bases.x + i].xyz;
    let vertex_static = contact_static[i];
    let d_hat = vertex_static.x;
    var total = vec3<f32>(0.0);
    var touched = false;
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
        if (dist < MIN_DISTANCE) {
            continue;
        }
        let surface_gap = dist - radius;
        if (!(surface_gap < d_hat)) {
            continue;
        }
        let n = away / dist;
        let f_n = params.material.x * (d_hat - surface_gap);
        var force = -f_n * n;
        let mu = 0.5 * (vertex_static.y + proxy.b_friction.w);
        if (mu > 0.0) {
            let motion_a = point_motion(proxy.a_radius.xyz, proxy.a_start.xyz);
            let motion_b = point_motion(proxy.b_friction.xyz, proxy.b_start.xyz);
            let slip = point_motion(x, x_start) - (motion_a + t * (motion_b - motion_a));
            let tangent = slip - n * dot(n, slip);
            force = force + (mu * f_n * friction_scale(length(tangent), params.friction.x)) * tangent;
        }
        total = total + force;
        touched = true;
    }
    if (touched) {
        add_grad_vec3(i, total);
    }
}
