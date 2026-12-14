// SPDX-License-Identifier: MPL-2.0
// Foliage contact detection, plant side (spec 141 § 6.2; `foliage_dynamics::contact_gpu`).
//
// The host bins every pusher's swept bounding sphere into a camera-centred 2D grid of 2 m cells
// (`starts`: per cell the first entry in `items`, cells row-major in z then x, one extra end entry;
// `items`: pusher indices in increasing order within a cell). One invocation per plant scans the
// cells within its reach plus the largest pusher radius, and keeps the pushers whose sphere
// reaches the plant: `|c - p|^2 <= (r + reach)^2`. It writes the number of such pushers and the
// smallest `MAX_NEAR` of their indices in increasing order (`PusherGrid::near_capped` is the CPU
// mirror). The `bone_contact` entry then tests the kept pushers' capsules against each plant's
// posed bone capsules, and the `contact_force` entry turns each bone's deepest contact into the
// modal contact force (see below).
//
// Original code (spec 141 § 6.2).

const MAX_NEAR: u32 = 15u;
const NEAR_STRIDE: u32 = 16u;

struct Params {
    // plants, pushers, invocations per dispatch row, grid cells per side
    counts: vec4<u32>,
    // grid origin x, grid origin z, cell edge (m), largest pusher radius (m)
    grid: vec4<f32>,
    // lower corner of the pusher centres' box (xyz), 0
    lo: vec4<f32>,
    // upper corner of the pusher centres' box (xyz), 0
    hi: vec4<f32>,
};

@group(0) @binding(0) var<uniform> P: Params;
// per pusher: centre xyz, swept radius
@group(0) @binding(1) var<storage, read> pushers: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read> starts: array<u32>;
@group(0) @binding(3) var<storage, read> items: array<u32>;
// per plant: point xyz, reach
@group(0) @binding(4) var<storage, read> plants: array<vec4<f32>>;
// per plant: count, then MAX_NEAR indices (unused slots hold 0xffffffff)
@group(0) @binding(5) var<storage, read_write> near: array<u32>;

fn finite(x: f32) -> bool {
    return (bitcast<u32>(x) & 0x7f800000u) != 0x7f800000u;
}

fn cell(v: f32, origin: f32) -> u32 {
    let n = f32(P.counts.w - 1u);
    return u32(clamp(floor((v - origin) / P.grid.z), 0.0, n));
}

@compute @workgroup_size(64)
fn plant_near(@builtin(global_invocation_id) id: vec3<u32>) {
    let i = id.y * P.counts.z + id.x;
    if i >= P.counts.x { return; }
    let base = i * NEAR_STRIDE;
    var best: array<u32, 15>;
    for (var k = 0u; k < MAX_NEAR; k = k + 1u) { best[k] = 0xffffffffu; }
    var total = 0u;
    var kept = 0u;
    let pl = plants[i];
    let p = pl.xyz;
    let reach = pl.w;
    let ok = finite(p.x) && finite(p.y) && finite(p.z) && finite(reach) && P.counts.y > 0u;
    // A margin above the exact bound, so rounding never drops a pusher the exact test keeps.
    let m = (P.grid.w + reach) * (1.0 + 1e-4) + 1e-3;
    let inside = all(p >= P.lo.xyz - vec3<f32>(m)) && all(p <= P.hi.xyz + vec3<f32>(m));
    if ok && inside {
        let dim = P.counts.w;
        let x0 = cell(p.x - m, P.grid.x);
        let x1 = cell(p.x + m, P.grid.x);
        let z0 = cell(p.z - m, P.grid.y);
        let z1 = cell(p.z + m, P.grid.y);
        for (var iz = z0; iz <= z1; iz = iz + 1u) {
            let row = iz * dim;
            let a = starts[row + x0];
            let b = starts[row + x1 + 1u];
            for (var e = a; e < b; e = e + 1u) {
                let j = items[e];
                let s = pushers[j];
                let d = s.xyz - p;
                let limit = s.w + reach;
                if d.x * d.x + d.y * d.y + d.z * d.z <= limit * limit {
                    total = total + 1u;
                    if kept < MAX_NEAR || j < best[MAX_NEAR - 1u] {
                        var at = min(kept, MAX_NEAR - 1u);
                        while at > 0u && best[at - 1u] > j {
                            best[at] = best[at - 1u];
                            at = at - 1u;
                        }
                        best[at] = j;
                        kept = min(kept + 1u, MAX_NEAR);
                    }
                }
            }
        }
    }
    near[base] = total;
    for (var k = 0u; k < MAX_NEAR; k = k + 1u) { near[base + 1u + k] = best[k]; }
}

// ---- Bone capsule test (spec 141 § 6.2, second half) ----
//
// One invocation per bone, run after `plant_near`; `bone_plant` names each bone's plant. For each
// pusher index `plant_near` kept for that plant, the bone's contact points under the current pose are
// tested against the pusher's capsules mapped into the plant's object space. A contact point is a
// sphere of the bone's capsule radius at `pivot + rotate(rotation, t (tip - rest pivot))`,
// `t = i / n` for `i` in `1..=n`; its penetration into a capsule is `radius_c + radius_b - dist`
// from the capsule's axis. Each bone gets its deepest positive penetration over the kept pushers,
// the first in (pusher, point, capsule) order on a tie. CPU mirror: `contact_gpu::mirror_bone_hits`.

const NO_PUSHER: u32 = 0xffffffffu;
const MAX_CAPSULES: u32 = 8u;

// per plant: the world-to-object affine map as three rows (xyz linear part, w translation), then
// [bone base, species, scale (f32 bits), 0]
@group(0) @binding(6) var<storage, read> frames: array<vec4<u32>>;
// per pusher: [first capsule entry, capsule count, 0, 0]; per capsule two entries, world space:
// [a xyz, radius], [b xyz, 0] (f32 bits)
@group(0) @binding(7) var<storage, read> caps: array<vec4<u32>>;
// per species: [bones, first bone entry, 0, 0]; per bone two entries: [tip - rest pivot xyz, capsule
// radius] (f32 bits), [contact points, 0, 0, 0]
@group(0) @binding(8) var<storage, read> contact_tables: array<vec4<u32>>;
// the bone pass's output (`bones_out` of foliage_modal.wgsl): per bone [prev rotation, prev pivot,
// cur rotation, cur pivot]
@group(0) @binding(9) var<storage, read> bones: array<vec4<f32>>;
// per bone (bone base + b): [point xyz, depth], [normal xyz, pusher index (u32 bits)], object space;
// depth 0 and pusher NO_PUSHER when no point penetrates
@group(0) @binding(10) var<storage, read_write> hits: array<vec4<f32>>;
// per bone (bone base + b): the index of the plant whose bone it is, 0xffffffff for a bone no plant
// covers; bound at the bones in use, so its length is the invocation count
@group(0) @binding(15) var<storage, read> bone_plant: array<u32>;

fn to_object(r0: vec4<f32>, r1: vec4<f32>, r2: vec4<f32>, p: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(
        r0.x * p.x + r0.y * p.y + r0.z * p.z + r0.w,
        r1.x * p.x + r1.y * p.y + r1.z * p.z + r1.w,
        r2.x * p.x + r2.y * p.y + r2.z * p.z + r2.w,
    );
}

fn quat_rotate(q: vec4<f32>, v: vec3<f32>) -> vec3<f32> {
    let t = cross(q.xyz, v) * 2.0;
    return v + t * q.w + cross(q.xyz, t);
}

fn closest_on_segment(p: vec3<f32>, a: vec3<f32>, b: vec3<f32>) -> vec3<f32> {
    let ab = b - a;
    let l = dot(ab, ab);
    var t = 0.0;
    if l > 0.0 {
        t = clamp(dot(p - a, ab) / l, 0.0, 1.0);
    }
    return a + ab * t;
}

@compute @workgroup_size(64)
fn bone_contact(@builtin(global_invocation_id) id: vec3<u32>) {
    // One invocation per bone (bone base + b), so neighboring invocations write neighboring hits.
    let g = id.y * P.counts.z + id.x;
    if g >= arrayLength(&bone_plant) { return; }
    let i = bone_plant[g];
    // A bone no plant covers keeps its old contents.
    if i >= P.counts.x { return; }
    let rec = frames[i * 4u + 3u];
    let head = contact_tables[rec.y];
    let b = g - rec.x;
    if b >= head.x { return; }
    let o = g * 2u;
    let kept = min(near[i * NEAR_STRIDE], MAX_NEAR);
    // Most plants have no pusher near: their bones write the no-hit record without reading the pose.
    if kept == 0u {
        // A runtime value: the bit pattern is a NaN, which a constant expression may not produce.
        var none_bits = NO_PUSHER;
        hits[o] = vec4<f32>(0.0);
        hits[o + 1u] = vec4<f32>(0.0, 0.0, 0.0, bitcast<f32>(none_bits));
        return;
    }
    let r0 = bitcast<vec4<f32>>(frames[i * 4u]);
    let r1 = bitcast<vec4<f32>>(frames[i * 4u + 1u]);
    let r2 = bitcast<vec4<f32>>(frames[i * 4u + 2u]);
    let scale = bitcast<f32>(rec.z);
    let e = contact_tables[head.y + 2u * b];
    let seg = bitcast<vec3<f32>>(e.xyz);
    let radius = bitcast<f32>(e.w);
    let n = contact_tables[head.y + 2u * b + 1u].x;
    let rot = bones[g * 4u + 2u];
    let pivot = bones[g * 4u + 3u].xyz;
    var best_depth = 0.0;
    var best_point = vec3<f32>(0.0);
    var best_normal = vec3<f32>(0.0);
    var best_pusher = NO_PUSHER;
    for (var k = 0u; k < kept; k = k + 1u) {
        let j = near[i * NEAR_STRIDE + 1u + k];
        let range = caps[j];
        let count = min(range.y, MAX_CAPSULES);
        // Capsules are mapped into object space per point rather than kept in a private array, which
        // would cost occupancy on every invocation.
        for (var pt = 1u; pt <= n; pt = pt + 1u) {
            let t = f32(pt) / f32(max(n, 1u));
            let p = pivot + quat_rotate(rot, seg * t);
            for (var c = 0u; c < count; c = c + 1u) {
                let wa = bitcast<vec4<f32>>(caps[range.x + 2u * c]);
                let wb = bitcast<vec4<f32>>(caps[range.x + 2u * c + 1u]);
                let a = to_object(r0, r1, r2, wa.xyz);
                let s = closest_on_segment(p, a, to_object(r0, r1, r2, wb.xyz));
                let d = p - s;
                let dist = sqrt(dot(d, d));
                var nrm = vec3<f32>(1.0, 0.0, 0.0);
                if dist > 1e-9 {
                    nrm = d * (1.0 / dist);
                }
                let depth = wa.w / scale + radius - dist;
                if depth > best_depth {
                    best_depth = depth;
                    best_point = p;
                    best_normal = nrm;
                    best_pusher = j;
                }
            }
        }
    }
    hits[o] = vec4<f32>(best_point, best_depth);
    hits[o + 1u] = vec4<f32>(best_normal, bitcast<f32>(best_pusher));
}

// ---- Contact force (spec 141 § 6.3 item 1, ADR-12391) ----
//
// One invocation per plant of `plant_near` (same index, run after `bone_contact`). Each bone with
// a hit gets `F = (k_c depth + c_c max((v_p - v_b) . n, 0)) max(strength, 0) n` at its deepest
// contact: `m_eff = 1 / sum_k (d_k . n)^2` over the bone's tip shapes `d_k`, `k_c = m_eff w^2`,
// `c_c = 2 m_eff w` with `w = pi / (2 dt)`, `v_b = sum_k d_k qd_k` from the current modal state and
// `v_p` the pusher's velocity mapped by the linear part of the plant's world-to-object map. Then,
// for each pusher the plant test kept, the forces of the bones whose hit names it are scaled
// together so their sum is at most `mass |v_p| / 0.25 s`. Bones without a hit, or whose shapes do
// not move along `n`, get zero. The result is the per-bone input `contact` of `modal_step`
// (foliage_modal.wgsl). CPU mirror: `contact_gpu::mirror_bone_forces`.

const MOMENTUM_DT_EFF: f32 = 0.25;

// per pusher two entries: [velocity xyz (world, m/s), mass (kg)], [strength, 0, 0, 0]
@group(0) @binding(11) var<storage, read> pusher_rows: array<vec4<f32>>;
// per species: [modes, shape stride (bones), first shape entry, w (f32 bits)]; tip shape of mode k
// and bone b at first + k * stride + b: [d xyz, 0] (f32 bits)
@group(0) @binding(12) var<storage, read> force_tables: array<vec4<u32>>;
// the current modal state of foliage_modal.wgsl, mode-major (k * plants + i): [q, qd]
@group(0) @binding(13) var<storage, read> modal_state: array<vec2<f32>>;
// per bone (bone base + b): [F xyz, 0], object space
@group(0) @binding(14) var<storage, read_write> forces: array<vec4<f32>>;

fn dot3(a: vec3<f32>, b: vec3<f32>) -> f32 {
    return a.x * b.x + a.y * b.y + a.z * b.z;
}

// The pusher's velocity in the plant's object space; zero when not finite.
fn object_velocity(r0: vec4<f32>, r1: vec4<f32>, r2: vec4<f32>, w: vec3<f32>) -> vec3<f32> {
    let v = vec3<f32>(
        r0.x * w.x + r0.y * w.y + r0.z * w.z,
        r1.x * w.x + r1.y * w.y + r1.z * w.z,
        r2.x * w.x + r2.y * w.y + r2.z * w.z,
    );
    if finite(v.x) && finite(v.y) && finite(v.z) {
        return v;
    }
    return vec3<f32>(0.0);
}

@compute @workgroup_size(64)
fn contact_force(@builtin(global_invocation_id) id: vec3<u32>) {
    let i = id.y * P.counts.z + id.x;
    if i >= P.counts.x { return; }
    let n = P.counts.x;
    let r0 = bitcast<vec4<f32>>(frames[i * 4u]);
    let r1 = bitcast<vec4<f32>>(frames[i * 4u + 1u]);
    let r2 = bitcast<vec4<f32>>(frames[i * 4u + 2u]);
    let rec = frames[i * 4u + 3u];
    let bone_base = rec.x;
    let bones = contact_tables[rec.y].x;
    let head = force_tables[rec.y];
    let modes = head.x;
    let stride = head.y;
    let omega = bitcast<f32>(head.w);
    for (var b = 0u; b < bones; b = b + 1u) {
        var f = vec3<f32>(0.0);
        let o = (bone_base + b) * 2u;
        let h0 = hits[o];
        let h1 = hits[o + 1u];
        let j = bitcast<u32>(h1.w);
        // A bone past the species' shape stride has no tip shapes in the force table.
        if j != NO_PUSHER && b < stride {
            let nrm = h1.xyz;
            var mobility = 0.0;
            var vb = vec3<f32>(0.0);
            for (var k = 0u; k < modes; k = k + 1u) {
                let d = bitcast<vec4<f32>>(force_tables[head.z + k * stride + b]).xyz;
                let dn = dot3(d, nrm);
                mobility = mobility + dn * dn;
                let qd = modal_state[k * n + i].y;
                vb = vec3<f32>(vb.x + d.x * qd, vb.y + d.y * qd, vb.z + d.z * qd);
            }
            if mobility > 1e-12 {
                let m_eff = 1.0 / mobility;
                let k_c = m_eff * omega * omega;
                let c_c = 2.0 * m_eff * omega;
                let row = pusher_rows[2u * j];
                let v = object_velocity(r0, r1, r2, row.xyz);
                let vrel = dot3(vec3<f32>(v.x - vb.x, v.y - vb.y, v.z - vb.z), nrm);
                let mag = (k_c * h0.w + c_c * max(vrel, 0.0)) * max(pusher_rows[2u * j + 1u].x, 0.0);
                f = vec3<f32>(nrm.x * mag, nrm.y * mag, nrm.z * mag);
            }
        }
        forces[bone_base + b] = vec4<f32>(f, 0.0);
    }
    // The momentum cap of each kept pusher over the bones whose hit names it.
    let kept = min(near[i * NEAR_STRIDE], MAX_NEAR);
    for (var e = 0u; e < kept; e = e + 1u) {
        let j = near[i * NEAR_STRIDE + 1u + e];
        var total = vec3<f32>(0.0);
        for (var b = 0u; b < bones; b = b + 1u) {
            if bitcast<u32>(hits[(bone_base + b) * 2u + 1u].w) == j {
                let f = forces[bone_base + b];
                total = vec3<f32>(total.x + f.x, total.y + f.y, total.z + f.z);
            }
        }
        let row = pusher_rows[2u * j];
        let v = object_velocity(r0, r1, r2, row.xyz);
        let cap = max(row.w, 0.0) * sqrt(dot3(v, v)) / MOMENTUM_DT_EFF;
        let m = sqrt(dot3(total, total));
        if m > cap && m > 0.0 {
            let s = cap / m;
            for (var b = 0u; b < bones; b = b + 1u) {
                if bitcast<u32>(hits[(bone_base + b) * 2u + 1u].w) == j {
                    let f = forces[bone_base + b];
                    forces[bone_base + b] = vec4<f32>(f.x * s, f.y * s, f.z * s, 0.0);
                }
            }
        }
    }
}
