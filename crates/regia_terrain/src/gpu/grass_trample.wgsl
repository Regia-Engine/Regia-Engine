// SPDX-License-Identifier: MPL-2.0
// The grass trample field's GPU mirror (spec 141 § 7.2, ADR-11174): `regia_terrain::grass::trample`
// is the authority; this applies its frame record to the texel buffer the blades read.
//
// One `u32` per texel (bits 31..16 the stamp tick relative to the field's epoch, 15..8 the
// strength byte, 7..0 the bend direction in 1/256 turns), toroidal storage (texel (ix, iz) at
// `rem(ix, side) + rem(iz, side) * side`). `cs_prepare` (one thread per texel) clears the whole
// field, moves the epoch and clears the texels entering the window; `cs_stamp` (one workgroup per
// stamp) writes each stamp's swept capsule with an atomic max, so the newest stamp wins whatever
// the order. Keep in step with `TrampleStamp::value_at` and `rebase_texel`.

struct TrampleParams {
    // origin x, origin z (texels), side, stamp count.
    window: vec4<i32>,
    // old window origin x, z, side, has an old window (1/0).
    old: vec4<i32>,
    // clear all (1/0), rebase shift (ticks, 65536 or more clears), unused ×2.
    ops: vec4<u32>,
    // texel size (m), unused ×3.
    texel: vec4<f32>,
}

struct TrampleStampGpu {
    // prev_a.xz, prev_b.xz.
    prev: vec4<f32>,
    // motion.xz, radius, unused.
    motion: vec4<f32>,
    // velocity blend xz, unused ×2.
    velocity: vec4<f32>,
    // relative tick << 16 | strength << 8 (the high bits), skip the old window (1/0), unused ×2.
    value: vec4<u32>,
}

@group(0) @binding(0) var<storage, read_write> trample_texels: array<atomic<u32>>;
@group(0) @binding(1) var<storage, read> trample_stamps: array<TrampleStampGpu>;
@group(0) @binding(2) var<uniform> trample_params: TrampleParams;

fn t_rem(a: i32, n: i32) -> i32 {
    let r = a % n;
    return select(r, r + n, r < 0);
}

fn t_index(ix: i32, iz: i32) -> u32 {
    let n = trample_params.window.z;
    return u32(t_rem(ix, n) + t_rem(iz, n) * n);
}

fn t_in_old(ix: i32, iz: i32) -> bool {
    let o = trample_params.old;
    return o.w != 0 && ix >= o.x && ix < o.x + o.z && iz >= o.y && iz < o.y + o.z;
}

// Every texel: a clear, the epoch move, the entering texels.
@compute @workgroup_size(8, 8, 1)
fn cs_prepare(@builtin(global_invocation_id) gid: vec3<u32>) {
    let w = trample_params.window;
    if (i32(gid.x) >= w.z || i32(gid.y) >= w.z) {
        return;
    }
    let ix = w.x + i32(gid.x);
    let iz = w.y + i32(gid.y);
    let i = t_index(ix, iz);
    var v = atomicLoad(&trample_texels[i]);
    if (trample_params.ops.x != 0u) {
        v = 0u;
    }
    let shift = trample_params.ops.y;
    if (shift >= 65536u) {
        v = 0u;
    } else if (shift > 0u) {
        let s = shift << 16u;
        v = select(0u, v - s, v >= s);
    }
    if (!t_in_old(ix, iz)) {
        v = 0u;
    }
    atomicStore(&trample_texels[i], v);
}

fn t_closest(p: vec2<f32>, a: vec2<f32>, b: vec2<f32>) -> vec2<f32> {
    let ab = b - a;
    let len2 = dot(ab, ab);
    var t = 0.0;
    if (len2 > 0.0) {
        t = clamp(dot(p - a, ab) / len2, 0.0, 1.0);
    }
    return a + ab * t;
}

fn t_dist2(p: vec2<f32>, a: vec2<f32>, b: vec2<f32>) -> f32 {
    let d = p - t_closest(p, a, b);
    return dot(d, d);
}

fn t_swept_dist2(s: TrampleStampGpu, p: vec2<f32>) -> f32 {
    let a = s.prev.xy;
    let b = s.prev.zw;
    let d = s.motion.xy;
    let u = b - a;
    let det = u.x * d.y - u.y * d.x;
    if (abs(det) > 1.0e-12) {
        let r = p - a;
        let sp = (r.x * d.y - r.y * d.x) / det;
        let tp = (u.x * r.y - u.y * r.x) / det;
        if (sp >= 0.0 && sp <= 1.0 && tp >= 0.0 && tp <= 1.0) {
            return 0.0;
        }
    }
    let ca = a + d;
    let cb = b + d;
    return min(min(t_dist2(p, a, b), t_dist2(p, b, cb)), min(t_dist2(p, cb, ca), t_dist2(p, ca, a)));
}

fn t_direction_byte(d: vec2<f32>) -> u32 {
    let turns = atan2(d.y, d.x) / 6.28318530718;
    let t = turns - floor(turns);
    return u32(round(t * 256.0)) & 0xffu;
}

// One stamp per workgroup; its 64 threads walk the stamp's texel box.
@compute @workgroup_size(64, 1, 1)
fn cs_stamp(@builtin(workgroup_id) wg: vec3<u32>, @builtin(local_invocation_index) li: u32) {
    let w = trample_params.window;
    if (i32(wg.x) >= w.w) {
        return;
    }
    let s = trample_stamps[wg.x];
    let texel = trample_params.texel.x;
    let r = s.motion.z;
    let a = s.prev.xy;
    let b = s.prev.zw;
    let ca = a + s.motion.xy;
    let cb = b + s.motion.xy;
    let lo = min(min(a, b), min(ca, cb)) - vec2<f32>(r);
    let hi = max(max(a, b), max(ca, cb)) + vec2<f32>(r);
    let x0 = max(i32(floor(lo.x / texel)), w.x);
    let z0 = max(i32(floor(lo.y / texel)), w.y);
    let x1 = min(i32(floor(hi.x / texel)), w.x + w.z - 1);
    let z1 = min(i32(floor(hi.y / texel)), w.y + w.z - 1);
    if (x1 < x0 || z1 < z0) {
        return;
    }
    let nx = u32(x1 - x0 + 1);
    let total = nx * u32(z1 - z0 + 1);
    for (var k = li; k < total; k = k + 64u) {
        let ix = x0 + i32(k % nx);
        let iz = z0 + i32(k / nx);
        if (s.value.y != 0u && t_in_old(ix, iz)) {
            continue;
        }
        let p = (vec2<f32>(f32(ix), f32(iz)) + vec2<f32>(0.5)) * texel;
        if (t_swept_dist2(s, p) > r * r) {
            continue;
        }
        // Away from the current axis without the motion's component, as `TrampleStamp::away_at`.
        var away = p - t_closest(p, ca, cb);
        let m = s.motion.xy;
        let m2 = dot(m, m);
        if (m2 > 1.0e-12) {
            away = away - m * (dot(away, m) / m2);
        }
        let len = sqrt(dot(away, away));
        var dir = vec2<f32>(0.0);
        if (len > 1.0e-4) {
            dir = away / len;
        }
        dir = dir + s.velocity.xy;
        if (dot(dir, dir) < 1.0e-12) {
            dir = vec2<f32>(1.0, 0.0);
        }
        atomicMax(&trample_texels[t_index(ix, iz)], s.value.x | t_direction_byte(dir));
    }
}
