// SPDX-License-Identifier: MPL-2.0
// Foliage dynamics T1 passes (spec 141 § 4.1-4.4, § 5.7, ADR-10994): the modal step and the bone
// rebuild. CPU mirror: `regia_render::foliage_dynamics::runtime` (same order of operations).
// Modal state is mode-major (`k * plants + i`), plants are sorted by species (spec 141 § 15.3).
//
// `tables` (u32 words, floats bit-cast) per species `s`:
//   header at 4 s:  [modes, samples, bones, mode_off], [proj_off, sample_off, bone_off, shape_off],
//                   [residual_off, dshape_off, bproj_off, bdrag_off],
//                   [reconfiguration, leaf_width, alpha_max, dt]
//   mode k:         mode_off + 3 k: [a00, a01, a10, a11], [b0, b1, omega, zeta], [gamma xyz, 0]
//   projection:     proj_off + k * samples + s: [W xyz, 0]
//   sample:         sample_off + s: [drag, mass, 0, 0]
//   bone b:         bone_off + 3 b: [rest pivot xyz, parent], [axis0, 0], [axis1, 0]
//   angle shape:    shape_off + k * bones + b: [phi0, phi1, 0, 0]
//   residual:       residual_off + 2 (b * samples + s): [row0 xyz, 0], [row1 xyz, 0]
//   tip shape:      dshape_off + k * bones + b: [d xyz, 0]
//   cop shape:      bproj_off + k * bones + b: [w xyz, 0] (velocity of the bone's centre of pressure per q̇_k)
//   bone drag:      bdrag_off + b: [drag, sample, 0, 0] (drag as f32 bits, sample as u32)
// `plants` per plant i, PLANT_STRIDE words-of-vec4: [species, bone_base, 0, 0] then, per tick slot
//   t < 4, 7 vec4: wind at the 4 sample points [u xyz, I_u], the ground acceleration [a xyz, 0],
//   the root displacement [D xyz, 0] and the root tilt quaternion (spec 141 § 5.7).
// `aux` per plant i, 7 vec4: the sample forces [F xyz, 0] x 4, [flutter phase, 0, 0, 0], the
//   tick's root displacement and tilt.
// `points` per point force, 2 vec4: [plant, bone, tick slot, 0], [F xyz, 0].
// `bones_out` per (bone_base + b): [previous rotation, previous pivot, current rotation, current pivot].
// `contact` per (bone_base + b): [F xyz, 0], the device contact force (foliage_contact.wgsl
//   `contact_force`, ADR-12391), added like a point force on that bone on tick slot 0 when
//   `flags.y` is 1.
// `deltas` per state delta, DELTA_STRIDE vec4: [plant (u32 bits), 0, 0, 0], then the mode pairs
//   [dq_k, dqd_k, dq_k+1, dqd_k+1]; one entry per plant, added to the current state by `state_delta`.

struct Params {
    // plants, stride_modes, point_count, tick_slot
    counts: vec4<u32>,
    // max_bones, plants per modal dispatch row, bone workgroups per dispatch layer, bone stride
    dims: vec4<u32>,
    // queued state deltas (`state_delta`), 1 when `modal_step` adds the per-bone `contact` forces
    // (else 0), 0, 0
    flags: vec4<u32>,
};

const NO_PARENT: u32 = 65535u;
const TAU: f32 = 6.2831855;
const PLANT_STRIDE: u32 = 29u;
const STROUHAL: f32 = 0.2;
const DELTA_STRIDE: u32 = 9u;

@group(0) @binding(0) var<uniform> P: Params;
@group(0) @binding(1) var<storage, read> tables: array<vec4<u32>>;
@group(0) @binding(2) var<storage, read> plants: array<vec4<u32>>;
@group(0) @binding(3) var<storage, read> state_in: array<vec2<f32>>;
@group(0) @binding(4) var<storage, read_write> state_out: array<vec2<f32>>;
@group(0) @binding(5) var<storage, read> aux_in: array<vec4<f32>>;
@group(0) @binding(6) var<storage, read_write> aux_out: array<vec4<f32>>;
@group(0) @binding(7) var<storage, read> points: array<vec4<u32>>;
@group(0) @binding(8) var<storage, read_write> bones_out: array<vec4<f32>>;
@group(0) @binding(9) var<storage, read> deltas: array<vec4<f32>>;
@group(0) @binding(10) var<storage, read> contact: array<vec4<f32>>;

fn tf(v: vec4<u32>) -> vec4<f32> {
    return bitcast<vec4<f32>>(v);
}

fn dot3(a: vec3<f32>, b: vec3<f32>) -> f32 {
    return a.x * b.x + a.y * b.y + a.z * b.z;
}

// `v + w.xyz * qd` for one projection row `w` (component-wise, as in the CPU mirror).
fn add_scaled(v: vec3<f32>, w4: vec4<u32>, qd: f32) -> vec3<f32> {
    let w = tf(w4).xyz;
    return vec3<f32>(v.x + w.x * qd, v.y + w.y * qd, v.z + w.z * qd);
}

// `v + W_k qd_k` for the `count` (1 to 4) modes of one step, in mode order.
fn add_modes(
    v: vec3<f32>,
    w0: vec4<u32>,
    w1: vec4<u32>,
    w2: vec4<u32>,
    w3: vec4<u32>,
    qd: vec4<f32>,
    count: u32,
) -> vec3<f32> {
    var o = add_scaled(v, w0, qd.x);
    if count > 1u { o = add_scaled(o, w1, qd.y); }
    if count > 2u { o = add_scaled(o, w2, qd.z); }
    if count > 3u { o = add_scaled(o, w3, qd.w); }
    return o;
}

// The four modes' `W_k . f` for one step's rows `w0`..`w3`.
fn dot_modes(w0: vec4<u32>, w1: vec4<u32>, w2: vec4<u32>, w3: vec4<u32>, f: vec3<f32>) -> vec4<f32> {
    return vec4<f32>(dot3(tf(w0).xyz, f), dot3(tf(w1).xyz, f), dot3(tf(w2).xyz, f), dot3(tf(w3).xyz, f));
}

// One mode's state update from its propagator rows `m0`, `m1` and generalized force `f`.
fn mode_update(st: vec2<f32>, m0: vec4<f32>, m1: vec4<f32>, f: f32) -> vec2<f32> {
    return vec2<f32>(m0.x * st.x + m0.y * st.y + m1.x * f, m0.z * st.x + m0.w * st.y + m1.y * f);
}

@compute @workgroup_size(64)
fn modal_step(@builtin(global_invocation_id) id: vec3<u32>) {
    let n = P.counts.x;
    let i = id.x + id.y * P.dims.y;
    if i >= n { return; }
    let rec = plants[i * PLANT_STRIDE];
    let sp = rec.x;
    let h0 = tables[sp * 4u];
    let h1 = tables[sp * 4u + 1u];
    let h2 = tables[sp * 4u + 2u];
    let h3 = tf(tables[sp * 4u + 3u]);
    let modes = h0.x;
    let samples = h0.y;
    let bones = h0.z;
    let exponent = 1.0 + h3.x;
    let slot = i * PLANT_STRIDE + 1u + P.counts.w * 7u;
    let a_g = tf(plants[slot + 4u]).xyz;
    let ground = any(a_g != vec3<f32>(0.0));
    // The modes go four per step (ADR-11551): the step's loads use mode indices clamped to the
    // last mode, so they are independent and issue together instead of one mode's round trip
    // at a time; results of the clamped duplicates are never used or written.
    let last_mode = max(modes, 1u) - 1u;
    // The drag of each bone on its own relative velocity at its centre of pressure, with the wind
    // of its sample point; the sample forces are the sums over each sample's bones (ADR-11051).
    var drag: array<vec3<f32>, 4>;
    for (var s = 0u; s < 4u; s = s + 1u) {
        drag[s] = vec3<f32>(0.0);
    }
    var genf: array<f32, 16>;
    for (var k = 0u; k < 16u; k = k + 1u) {
        genf[k] = 0.0;
    }
    for (var b = 0u; b < bones; b = b + 1u) {
        let bd = tables[h2.w + b];
        let c = bitcast<f32>(bd.x);
        let s = bd.y;
        if c <= 0.0 || s >= samples {
            continue;
        }
        // The bone's velocity v = sum_k W_kb qd_k; the sum keeps the k order.
        var v = vec3<f32>(0.0);
        for (var k = 0u; k < modes; k = k + 4u) {
            let count = min(modes - k, 4u);
            let k1 = min(k + 1u, last_mode);
            let k2 = min(k + 2u, last_mode);
            let k3 = min(k + 3u, last_mode);
            let qd = vec4<f32>(
                state_in[k * n + i].y,
                state_in[k1 * n + i].y,
                state_in[k2 * n + i].y,
                state_in[k3 * n + i].y,
            );
            v = add_modes(
                v,
                tables[h2.z + k * bones + b],
                tables[h2.z + k1 * bones + b],
                tables[h2.z + k2 * bones + b],
                tables[h2.z + k3 * bones + b],
                qd,
                count,
            );
        }
        let u = tf(plants[slot + s]).xyz;
        let rel = vec3<f32>(u.x - v.x, u.y - v.y, u.z - v.z);
        let mag = sqrt(dot3(rel, rel));
        var g = 0.0;
        if mag > 0.0 {
            g = c * pow(mag, exponent);
        }
        let f = vec3<f32>(g * rel.x, g * rel.y, g * rel.z);
        drag[s] = vec3<f32>(drag[s].x + f.x, drag[s].y + f.y, drag[s].z + f.z);
        // Each mode's generalized force gains W_kb . f; each mode's sum keeps the bone order.
        for (var k = 0u; k < modes; k = k + 4u) {
            let count = min(modes - k, 4u);
            let w = dot_modes(
                tables[h2.z + k * bones + b],
                tables[h2.z + min(k + 1u, last_mode) * bones + b],
                tables[h2.z + min(k + 2u, last_mode) * bones + b],
                tables[h2.z + min(k + 3u, last_mode) * bones + b],
                f,
            );
            genf[k] = genf[k] + w.x;
            if count > 1u { genf[k + 1u] = genf[k + 1u] + w.y; }
            if count > 2u { genf[k + 2u] = genf[k + 2u] + w.z; }
            if count > 3u { genf[k + 3u] = genf[k + 3u] + w.w; }
        }
    }
    for (var s = 0u; s < 4u; s = s + 1u) {
        var fs = vec3<f32>(0.0);
        if s < samples {
            let sd = tf(tables[h1.y + s]);
            fs = drag[s];
            if ground {
                fs = vec3<f32>(fs.x - sd.y * a_g.x, fs.y - sd.y * a_g.y, fs.z - sd.y * a_g.z);
            }
        }
        aux_out[i * 7u + s] = vec4<f32>(fs, 0.0);
    }
    let with_contact = P.flags.y == 1u;
    for (var k = 0u; k < modes; k = k + 4u) {
        let count = min(modes - k, 4u);
        let k1 = min(k + 1u, last_mode);
        let k2 = min(k + 2u, last_mode);
        let k3 = min(k + 3u, last_mode);
        var f = vec4<f32>(genf[k], genf[k1], genf[k2], genf[k3]);
        if ground {
            f = vec4<f32>(
                f.x - dot3(tf(tables[h0.w + 3u * k + 2u]).xyz, a_g),
                f.y - dot3(tf(tables[h0.w + 3u * k1 + 2u]).xyz, a_g),
                f.z - dot3(tf(tables[h0.w + 3u * k2 + 2u]).xyz, a_g),
                f.w - dot3(tf(tables[h0.w + 3u * k3 + 2u]).xyz, a_g),
            );
        }
        // Each mode's contact sum keeps the bone order, then its point-force sum the point order;
        // one pass serves the step's modes.
        var extra = vec4<f32>(0.0);
        if with_contact {
            for (var b = 0u; b < bones; b = b + 1u) {
                let force = contact[rec.y + b].xyz;
                let shape = h2.y + b;
                extra = vec4<f32>(
                    extra.x + dot3(tf(tables[shape + k * bones]).xyz, force),
                    extra.y + dot3(tf(tables[shape + k1 * bones]).xyz, force),
                    extra.z + dot3(tf(tables[shape + k2 * bones]).xyz, force),
                    extra.w + dot3(tf(tables[shape + k3 * bones]).xyz, force),
                );
            }
        }
        for (var p = 0u; p < P.counts.z; p = p + 1u) {
            let pr = points[2u * p];
            if pr.x == i && pr.z == P.counts.w && pr.y < bones {
                let force = tf(points[2u * p + 1u]).xyz;
                let shape = h2.y + pr.y;
                extra = vec4<f32>(
                    extra.x + dot3(tf(tables[shape + k * bones]).xyz, force),
                    extra.y + dot3(tf(tables[shape + k1 * bones]).xyz, force),
                    extra.z + dot3(tf(tables[shape + k2 * bones]).xyz, force),
                    extra.w + dot3(tf(tables[shape + k3 * bones]).xyz, force),
                );
            }
        }
        f = vec4<f32>(f.x + extra.x, f.y + extra.y, f.z + extra.z, f.w + extra.w);
        let o0 = mode_update(state_in[k * n + i], tf(tables[h0.w + 3u * k]), tf(tables[h0.w + 3u * k + 1u]), f.x);
        let o1 = mode_update(state_in[k1 * n + i], tf(tables[h0.w + 3u * k1]), tf(tables[h0.w + 3u * k1 + 1u]), f.y);
        let o2 = mode_update(state_in[k2 * n + i], tf(tables[h0.w + 3u * k2]), tf(tables[h0.w + 3u * k2 + 1u]), f.z);
        let o3 = mode_update(state_in[k3 * n + i], tf(tables[h0.w + 3u * k3]), tf(tables[h0.w + 3u * k3 + 1u]), f.w);
        state_out[k * n + i] = o0;
        if count > 1u { state_out[k1 * n + i] = o1; }
        if count > 2u { state_out[k2 * n + i] = o2; }
        if count > 3u { state_out[k3 * n + i] = o3; }
    }
    let top = tf(plants[slot + max(samples, 1u) - 1u]).xyz;
    let speed = sqrt(dot3(top, top));
    let hz = clamp(STROUHAL * speed / h3.y, 2.0, 14.0);
    var psi = aux_in[i * 7u + 4u].x + TAU * hz * h3.w;
    if psi >= TAU {
        psi = psi - TAU;
    }
    aux_out[i * 7u + 4u] = vec4<f32>(psi, 0.0, 0.0, 0.0);
    aux_out[i * 7u + 5u] = tf(plants[slot + 5u]);
    aux_out[i * 7u + 6u] = tf(plants[slot + 6u]);
}

// Adds each queued delta to its plant's current state in place (a T2 release, spec 141 § 6.3
// item 4; CPU mirror `ModalBank::add_plant_state`). `state_out` is the current tick's buffer here.
// One thread per entry; the host merges a plant's deltas into one entry, so no two threads write
// the same slot.
@compute @workgroup_size(64)
fn state_delta(@builtin(global_invocation_id) id: vec3<u32>) {
    let e = id.x;
    if e >= P.flags.x { return; }
    let n = P.counts.x;
    let base = e * DELTA_STRIDE;
    let i = bitcast<u32>(deltas[base].x);
    if i >= n { return; }
    let modes = min(P.counts.y, 2u * (DELTA_STRIDE - 1u));
    for (var k = 0u; k < modes; k = k + 1u) {
        let v = deltas[base + 1u + k / 2u];
        var d = v.xy;
        if (k & 1u) == 1u {
            d = v.zw;
        }
        let st = state_out[k * n + i];
        state_out[k * n + i] = vec2<f32>(st.x + d.x, st.y + d.y);
    }
}

fn quat_mul(a: vec4<f32>, b: vec4<f32>) -> vec4<f32> {
    return vec4<f32>(
        a.w * b.x + a.x * b.w + a.y * b.z - a.z * b.y,
        a.w * b.y - a.x * b.z + a.y * b.w + a.z * b.x,
        a.w * b.z + a.x * b.y - a.y * b.x + a.z * b.w,
        a.w * b.w - a.x * b.x - a.y * b.y - a.z * b.z,
    );
}

fn cross3(a: vec3<f32>, b: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(a.y * b.z - a.z * b.y, a.z * b.x - a.x * b.z, a.x * b.y - a.y * b.x);
}

fn quat_rotate(q: vec4<f32>, v: vec3<f32>) -> vec3<f32> {
    let t = cross3(q.xyz, v) * 2.0;
    return v + t * q.w + cross3(q.xyz, t);
}

// The exponential-map joint rotation of a bone from its two angle coordinates.
fn joint_rotation(a0: f32, a1: f32, x0: vec3<f32>, x1: vec3<f32>, alpha_max: f32) -> vec4<f32> {
    let v = vec3<f32>(a0 * x0.x + a1 * x1.x, a0 * x0.y + a1 * x1.y, a0 * x0.z + a1 * x1.z);
    let m = sqrt(dot3(v, v));
    if m > 0.0 {
        let clamped = alpha_max * tanh(m / alpha_max);
        let h = 0.5 * clamped;
        let k = sin(h) / m;
        return vec4<f32>(v * k, cos(h));
    }
    return vec4<f32>(0.0, 0.0, 0.0, 1.0);
}

// Joint rotations of bone b for plant i on the previous ([0]) and current ([1]) tick. Both ticks
// share one read of the species tables; each tick's sums keep the CPU mirror's order.
fn local_rotations(i: u32, n: u32, sp: u32, b: u32) -> array<vec4<f32>, 2> {
    let h0 = tables[sp * 4u];
    let h1 = tables[sp * 4u + 1u];
    let h2 = tables[sp * 4u + 2u];
    let h3 = tf(tables[sp * 4u + 3u]);
    let modes = h0.x;
    let samples = h0.y;
    let bones = h0.z;
    // [p0, p1, c0, c1]: both angle sums of both ticks. The modes go four per step with clamped
    // indices (ADR-11598, as ADR-11551 does in the modal step) so the step's loads issue
    // together; each sum keeps the k order, then the sample order.
    var a = vec4<f32>(0.0);
    let last_mode = max(modes, 1u) - 1u;
    for (var k = 0u; k < modes; k = k + 4u) {
        let count = min(modes - k, 4u);
        let k1 = min(k + 1u, last_mode);
        let k2 = min(k + 2u, last_mode);
        let k3 = min(k + 3u, last_mode);
        let phi0 = tf(tables[h1.w + k * bones + b]);
        let phi1 = tf(tables[h1.w + k1 * bones + b]);
        let phi2 = tf(tables[h1.w + k2 * bones + b]);
        let phi3 = tf(tables[h1.w + k3 * bones + b]);
        let qp = vec4<f32>(state_in[k * n + i].x, state_in[k1 * n + i].x, state_in[k2 * n + i].x, state_in[k3 * n + i].x);
        let qc = vec4<f32>(state_out[k * n + i].x, state_out[k1 * n + i].x, state_out[k2 * n + i].x, state_out[k3 * n + i].x);
        a = add_angles(a, phi0.xy, qp.x, qc.x);
        if count > 1u { a = add_angles(a, phi1.xy, qp.y, qc.y); }
        if count > 2u { a = add_angles(a, phi2.xy, qp.z, qc.z); }
        if count > 3u { a = add_angles(a, phi3.xy, qp.w, qc.w); }
    }
    for (var s = 0u; s < samples; s = s + 1u) {
        let r0 = tf(tables[h2.x + 2u * (b * samples + s)]).xyz;
        let r1 = tf(tables[h2.x + 2u * (b * samples + s) + 1u]).xyz;
        let fp = aux_in[i * 7u + s].xyz;
        let fc = aux_out[i * 7u + s].xyz;
        a = vec4<f32>(a.x + dot3(r0, fp), a.y + dot3(r1, fp), a.z + dot3(r0, fc), a.w + dot3(r1, fc));
    }
    let x0 = tf(tables[h1.z + 3u * b + 1u]).xyz;
    let x1 = tf(tables[h1.z + 3u * b + 2u]).xyz;
    let previous = joint_rotation(a.x, a.y, x0, x1, h3.z);
    return array<vec4<f32>, 2>(previous, joint_rotation(a.z, a.w, x0, x1, h3.z));
}

// One mode's term of both ticks' angle sums: [p0, p1, c0, c1] + [phi qp, phi qc].
fn add_angles(a: vec4<f32>, phi: vec2<f32>, qp: f32, qc: f32) -> vec4<f32> {
    return vec4<f32>(a.x + phi.x * qp, a.y + phi.y * qp, a.z + phi.x * qc, a.w + phi.y * qc);
}

// The root frame of one tick: displacement and tilt applied to the chain's pose.
fn root_frame(
    rot: vec4<f32>,
    base: vec3<f32>,
    acc: vec3<f32>,
    t: vec3<f32>,
    tilt: vec4<f32>,
) -> array<vec4<f32>, 2> {
    if all(t == vec3<f32>(0.0)) && all(tilt == vec4<f32>(0.0, 0.0, 0.0, 1.0)) {
        return array<vec4<f32>, 2>(rot, vec4<f32>(base + acc, 1.0));
    }
    return array<vec4<f32>, 2>(quat_mul(tilt, rot), vec4<f32>((base + t) + quat_rotate(tilt, acc), 1.0));
}

// Bone b's posed transforms on both ticks: [previous rotation, previous pivot, current rotation,
// current pivot]. One walk up to the root (no stack) composes both ticks; the rest pivots and
// parent links come from the workgroup copy made before the barrier, so the walk's dependent
// loads stay on chip.
fn compose(i: u32, cache_base: u32, bones: u32, b: u32) -> array<vec4<f32>, 4> {
    var rot_p = cached_previous[cache_base + b];
    var rot_c = cached_current[cache_base + b];
    var acc_p = vec3<f32>(0.0);
    var acc_c = vec3<f32>(0.0);
    var rc = cached_rest[cache_base + b];
    var parent = rc.w;
    var guard = 0u;
    loop {
        if parent == NO_PARENT || guard >= bones { break; }
        let lp = cached_previous[cache_base + parent];
        let lc = cached_current[cache_base + parent];
        let rp = cached_rest[cache_base + parent];
        let arm = tf(rc).xyz - tf(rp).xyz;
        acc_p = quat_rotate(lp, arm + acc_p);
        acc_c = quat_rotate(lc, arm + acc_c);
        rot_p = quat_mul(lp, rot_p);
        rot_c = quat_mul(lc, rot_c);
        rc = rp;
        parent = rp.w;
        guard = guard + 1u;
    }
    let base = tf(rc).xyz;
    let prev = root_frame(rot_p, base, acc_p, aux_in[i * 7u + 5u].xyz, aux_in[i * 7u + 6u]);
    let cur = root_frame(rot_c, base, acc_c, aux_out[i * 7u + 5u].xyz, aux_out[i * 7u + 6u]);
    return array<vec4<f32>, 4>(prev[0], prev[1], cur[0], cur[1]);
}

// Disjoint slices for small plants; one entire slice for rigs above 64 bones.
// The total is at most MAX_PLANT_BONES (256), or 64 entries for packed small rigs.
#ifdef FOLIAGE_CACHE_64
const CACHE_BONES: u32 = 64u;
#else
#ifdef FOLIAGE_CACHE_128
const CACHE_BONES: u32 = 128u;
#else
const CACHE_BONES: u32 = 256u;
#endif
#endif
var<workgroup> cached_previous: array<vec4<f32>, CACHE_BONES>;
var<workgroup> cached_current: array<vec4<f32>, CACHE_BONES>;
// Each bone's [rest pivot xyz, parent] record (the table's first bone word, bits unchanged).
var<workgroup> cached_rest: array<vec4<u32>, CACHE_BONES>;

@compute @workgroup_size(64)
fn bone_pass(
    @builtin(workgroup_id) group: vec3<u32>,
    @builtin(local_invocation_index) lane: u32,
) {
    let n = P.counts.x;
    let stride = P.dims.w;
    let plants_per_group = max(64u / stride, 1u);
    let local_plant = lane / min(stride, 64u);
    let i = (group.y + group.z * P.dims.z) * plants_per_group + local_plant;
    let cache_base = local_plant * stride;
    let first_bone = lane % min(stride, 64u);
    // No invocation may return before the barrier, even in the final partial workgroup.
    var bones = 0u;
    var bone_base = 0u;
    if i < n {
        let rec = plants[i * PLANT_STRIDE];
        let sp = rec.x;
        bone_base = rec.y;
        bones = tables[sp * 4u].z;
        let bone_off = tables[sp * 4u + 1u].z;
        for (var b = first_bone; b < bones; b = b + 64u) {
            let r = local_rotations(i, n, sp, b);
            cached_previous[cache_base + b] = r[0];
            cached_current[cache_base + b] = r[1];
            cached_rest[cache_base + b] = tables[bone_off + 3u * b];
        }
    }
    workgroupBarrier();
    if i >= n { return; }
    for (var b = first_bone; b < bones; b = b + 64u) {
        let pose = compose(i, cache_base, bones, b);
        let o = (bone_base + b) * 4u;
        bones_out[o] = pose[0];
        bones_out[o + 1u] = pose[1];
        bones_out[o + 2u] = pose[2];
        bones_out[o + 3u] = pose[3];
    }
}
