// SPDX-License-Identifier: MIT
// Ported from Swash (https://github.com/Zicore/swash, commit 339d120, MIT),
// src/sim/water.wgsl, src/sim/surf.wgsl, src/shaders/foam.wgsl, and src/shaders/noise.wgsl.
// Copyright (c) 2026 Zicore.
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without restriction,
// including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so,
// subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or substantial
// portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT
// LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN
// NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY,
// WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
// SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
//
// Shallow-water swash solver (B1: Stelling & Duinmeijer 2003) and surf pass (B2: bore fronts,
// roller, foam shedding, dual-phase 2.4 s drift, and exported wetness / last-wet-time mask).
// Uses storage buffers with 256-byte aligned row strides so all GPU targets (Vulkan, DX12, Metal,
// Android Vulkan, lavapipe) run without optional float-texture features.

const SWASH_DRY: f32 = 0.0004;
const SWASH_WAVE_COURANT: f32 = 0.66;
const SWASH_FLOW_COURANT_THIN: f32 = 0.45;
const SWASH_FLOW_COURANT_DEEP: f32 = 0.30;
const SWASH_WETNESS_THRESHOLD: f32 = 0.0005;
const FRONT_WET: f32 = 0.004;
const FRONT_SLOPE: f32 = 0.2;
const FRONT_REACH: f32 = 1.1;
const BREAKER_ONSET: f32 = 0.7;
const TAU: f32 = 6.283185307179586;

struct SwashParams {
    // x: nx, y: nz, z: stride4 (vec4 row stride), w: stride2 (vec2 row stride)
    grid: vec4<u32>,
    // x: rim_edges bitmask, y: drift_reset bitmask (1=A, 2=B, 3=both), z: reset flag, w: bed_sync flag
    flags: vec4<u32>,
    // x: dt (substep), y: dx (cell_size), z: frame_dt, w: sub_time
    timing: vec4<f32>,
    // x: origin_x, y: origin_z, z: sea_level, w: gravity
    world: vec4<f32>,
    // x: manning, y: calm, z: rim_width, w: breaking_index
    phys: vec4<f32>,
    // x: foam_gain, y: foam_life, z: wet_dry_seconds, w: sim_time
    surf: vec4<f32>,
    // x: wave_amplitude, y: wave_period, z: wave_dir_x, w: wave_dir_z
    wave: vec4<f32>,
    // x: cos_yaw, y: sin_yaw, z: wave_variation, w: side_taper_width
    orient: vec4<f32>,
    // x: recenter_di, y: recenter_dj, z: wave_seed (bitcast i32), w: 0
    shift_seed: vec4<i32>,
}

@group(0) @binding(0) var<uniform> params: SwashParams;

// Shared compute buffer slots (at most 5 storage buffers per entry point).
@group(1) @binding(0) var<storage, read> buf_ro0: array<vec4<f32>>;
@group(1) @binding(1) var<storage, read> buf_ro1: array<vec4<f32>>;
@group(1) @binding(2) var<storage, read> buf_ro2: array<vec4<f32>>;
@group(1) @binding(3) var<storage, read_write> buf_rw0: array<vec4<f32>>;
@group(1) @binding(4) var<storage, read_write> buf_rw1: array<vec2<f32>>;
@group(1) @binding(5) var<storage, read> bed_ro: array<f32>;
@group(1) @binding(6) var<storage, read> wet_ro: array<vec2<f32>>;

fn idx4(i: i32, j: i32) -> u32 {
    let nx = i32(params.grid.x);
    let nz = i32(params.grid.y);
    let ci = clamp(i, 0, nx - 1);
    let cj = clamp(j, 0, nz - 1);
    return u32(cj) * params.grid.z + u32(ci);
}

fn idx2(i: i32, j: i32) -> u32 {
    let nx = i32(params.grid.x);
    let nz = i32(params.grid.y);
    let ci = clamp(i, 0, nx - 1);
    let cj = clamp(j, 0, nz - 1);
    return u32(cj) * params.grid.w + u32(ci);
}

fn load_ro0(i: i32, j: i32) -> vec4<f32> {
    return buf_ro0[idx4(i, j)];
}

fn load_ro2(i: i32, j: i32) -> vec4<f32> {
    return buf_ro2[idx4(i, j)];
}

fn sample_ro2_bilinear(u: f32, v: f32) -> vec4<f32> {
    let nx = f32(params.grid.x);
    let nz = f32(params.grid.y);
    let px = u * nx - 0.5;
    let py = v * nz - 0.5;
    let i0 = i32(floor(px));
    let j0 = i32(floor(py));
    let fx = px - f32(i0);
    let fy = py - f32(j0);
    let t00 = load_ro2(i0, j0);
    let t10 = load_ro2(i0 + 1, j0);
    let t01 = load_ro2(i0, j0 + 1);
    let t11 = load_ro2(i0 + 1, j0 + 1);
    return mix(mix(t00, t10, fx), mix(t01, t11, fx), fy);
}

fn deep_share(h: f32) -> f32 {
    return smoothstep(0.6, 1.5, h);
}

fn face_depth(a: vec4<f32>, b: vec4<f32>, vel: f32) -> f32 {
    let bed = max(a.w, b.w);
    let za = a.x + a.w;
    let zb = b.x + b.w;
    let up = select(select(max(za, zb), zb, vel < 0.0), za, vel > 0.0);
    return max(up - bed, 0.0);
}

fn face_gravity(a: vec4<f32>, b: vec4<f32>, k: f32) -> f32 {
    let h = max(max(a.x + a.w, b.x + b.w) - max(a.w, b.w), 1e-4);
    return min(params.world.w, SWASH_WAVE_COURANT * SWASH_WAVE_COURANT / max(k * k * h, 1e-12));
}

fn is_finite(x: f32) -> bool {
    return (bitcast<u32>(x) & 0x7f800000u) != 0x7f800000u;
}

fn cell_world_pos(i: i32, j: i32) -> vec2<f32> {
    let dx = params.timing.y;
    let nx = f32(params.grid.x);
    let nz = f32(params.grid.y);
    let lx = (f32(i) + 0.5 - 0.5 * nx) * dx;
    let lz = (f32(j) + 0.5 - 0.5 * nz) * dx;
    let c = params.orient.x;
    let s = params.orient.y;
    return params.world.xy + vec2<f32>(lx * c - lz * s, lx * s + lz * c);
}

fn swash_seed_hash(seed: u32, channel: u32) -> f32 {
    var v = seed * 747796405u + 2891336453u;
    v = v ^ (channel * 2654435769u);
    v = v * 747796405u + 2891336453u;
    v = ((v >> ((v >> 28u) + 4u)) ^ v) * 277803737u;
    v = (v >> 22u) ^ v;
    return f32(v >> 8u) * (1.0 / 16777216.0);
}

fn swash_smootherstep(t: f32) -> f32 {
    let s = clamp(t, 0.0, 1.0);
    return clamp(s * s * s * (s * (s * 6.0 - 15.0) + 10.0), 0.0, 1.0);
}

fn damp_dry(wetness: f32, dt: f32, dry_seconds: f32) -> f32 {
    let t_dry = max(dry_seconds, 1.0);
    return max(0.0, wetness - dt * (0.45 + 0.55 * wetness) * 1.45 / t_dry);
}

fn front_profile(t: f32) -> f32 {
    let s = clamp(t, 0.0, 1.0);
    return s * s * (10.0 + s * (-20.0 + s * (15.0 - 4.0 * s)));
}

fn front_width(height: f32, strength: f32, dx: f32) -> f32 {
    let min_w = 2.5 * dx;
    return clamp(mix(1.5, 2.7, strength) * height + 0.05, min_w, max(FRONT_REACH, min_w));
}

fn foam_strain_ratio(j00: f32, j10: f32, j01: f32, j11: f32) -> f32 {
    let det = j00 * j11 - j01 * j10;
    let sum = j00 * j00 + j10 * j10 + j01 * j01 + j11 * j11;
    let root = sqrt(max(sum * sum - 4.0 * det * det, 0.0));
    let big = sqrt(max(0.5 * (sum + root), 1e-4));
    let small = max(sqrt(max(0.5 * (sum - root), 0.0)), 0.05 * big);
    return big / small;
}

// ---------------------------------------------------------------------------
// B1 Pass 0: Prepare (bed sync, reset, recenter shift, NaN recovery)
// ---------------------------------------------------------------------------
@compute @workgroup_size(8, 8)
fn cs_prepare(@builtin(global_invocation_id) gid: vec3<u32>) {
    if (gid.x >= params.grid.x || gid.y >= params.grid.y) {
        return;
    }
    let i = i32(gid.x);
    let j = i32(gid.y);
    let nx = i32(params.grid.x);
    let nz = i32(params.grid.y);
    let cell = idx4(i, j);
    let bed_idx = gid.y * params.grid.x + gid.x;
    let new_bed = bed_ro[bed_idx];
    let sea = params.world.z;
    var s = buf_ro0[cell];

    if (params.flags.z == 2u) {
        let oi = i + params.shift_seed.x;
        let oj = j + params.shift_seed.y;
        if (oi >= 0 && oi < nx && oj >= 0 && oj < nz) {
            s = buf_ro0[idx4(oi, oj)];
            if (is_finite(new_bed)) {
                s.w = new_bed;
            }
        } else {
            let b = select(sea, new_bed, is_finite(new_bed));
            s = vec4<f32>(max(sea - b, 0.0), 0.0, 0.0, b);
        }
    } else if (params.flags.z != 0u) {
        let b = select(sea, new_bed, is_finite(new_bed));
        s = vec4<f32>(max(sea - b, 0.0), 0.0, 0.0, b);
    } else {
        if (params.flags.w != 0u && is_finite(new_bed)) {
            // Preserve water column depth s.x when bed height changes (volume-conserving crater edit).
            s.w = new_bed;
        }
        if (!(is_finite(s.x) && is_finite(s.y) && is_finite(s.z) && is_finite(s.w))) {
            let b = select(sea, new_bed, is_finite(new_bed));
            s = vec4<f32>(max(sea - b, 0.0), 0.0, 0.0, b);
        }
    }
    buf_rw0[cell] = s;
}

// Shifts a vec4 field (foam or drift) by (shift_seed.x, shift_seed.y) during recenter; newly
// uncovered cells clear cleanly to zero (ADR-16528).
@compute @workgroup_size(8, 8)
fn cs_recenter_vec4(@builtin(global_invocation_id) gid: vec3<u32>) {
    if (gid.x >= params.grid.x || gid.y >= params.grid.y) {
        return;
    }
    let i = i32(gid.x);
    let j = i32(gid.y);
    let nx = i32(params.grid.x);
    let nz = i32(params.grid.y);
    let oi = i + params.shift_seed.x;
    let oj = j + params.shift_seed.y;
    let cell = idx4(i, j);
    if (oi >= 0 && oi < nx && oj >= 0 && oj < nz) {
        buf_rw0[cell] = buf_ro0[idx4(oi, oj)];
    } else {
        buf_rw0[cell] = vec4<f32>(0.0);
    }
}

// Shifts the vec2 wetness mask during recenter; newly uncovered cells initialize from the new
// shifted state's depth (buf_ro0).
@compute @workgroup_size(8, 8)
fn cs_recenter_wet(@builtin(global_invocation_id) gid: vec3<u32>) {
    if (gid.x >= params.grid.x || gid.y >= params.grid.y) {
        return;
    }
    let i = i32(gid.x);
    let j = i32(gid.y);
    let nx = i32(params.grid.x);
    let nz = i32(params.grid.y);
    let oi = i + params.shift_seed.x;
    let oj = j + params.shift_seed.y;
    let wcell = idx2(i, j);
    if (oi >= 0 && oi < nx && oj >= 0 && oj < nz) {
        buf_rw1[wcell] = wet_ro[idx2(oi, oj)];
    } else {
        let h = buf_ro0[idx4(i, j)].x;
        if (h >= SWASH_WETNESS_THRESHOLD) {
            buf_rw1[wcell] = vec2<f32>(1.0, params.surf.w);
        } else {
            buf_rw1[wcell] = vec2<f32>(0.0, -1.0);
        }
    }
}

// ---------------------------------------------------------------------------
// B1 Pass 1: Momentum (Stelling & Duinmeijer 2003)
// ---------------------------------------------------------------------------
@compute @workgroup_size(8, 8)
fn cs_momentum(@builtin(global_invocation_id) gid: vec3<u32>) {
    if (gid.x >= params.grid.x || gid.y >= params.grid.y) {
        return;
    }
    let i = i32(gid.x);
    let j = i32(gid.y);
    let nx = i32(params.grid.x);
    let nz = i32(params.grid.y);
    let cell = idx4(i, j);

    let C = load_ro0(i, j);
    let E = load_ro0(i + 1, j);
    let W = load_ro0(i - 1, j);
    let S = load_ro0(i, j + 1);
    let N = load_ro0(i, j - 1);

    if (C.x + E.x + S.x < SWASH_DRY) {
        buf_rw0[cell] = vec4<f32>(C.x, 0.0, 0.0, C.w);
        return;
    }

    let EE = load_ro0(i + 2, j);
    let SS = load_ro0(i, j + 2);
    let SE = load_ro0(i + 1, j + 1);
    let NE = load_ro0(i + 1, j - 1);
    let SW = load_ro0(i - 1, j + 1);

    let dt = params.timing.x;
    let dx = params.timing.y;
    let g = params.world.w;
    let manning = params.phys.x;
    let k = dt / dx;
    let calm = min(params.phys.y, 0.07 * dx * dx / dt) * dt / (dx * dx);

    let headC = C.x + C.w;
    let qxW = face_depth(W, C, W.y) * W.y;
    let hE = face_depth(C, E, C.y);
    let qxC = hE * C.y;
    let qxE = face_depth(E, EE, E.y) * E.y;
    let qzN = face_depth(N, C, N.z) * N.z;
    let hS = face_depth(C, S, C.z);
    let qzC = hS * C.z;
    let qzS = face_depth(S, SS, S.z) * S.z;
    let qzE = face_depth(E, SE, E.z) * E.z;
    let qzNE = face_depth(NE, E, NE.z) * NE.z;
    let qxS = face_depth(S, SE, S.y) * S.y;
    let qxSW = face_depth(SW, S, SW.y) * SW.y;

    let outC = qxC - qxW + qzC - qzN;
    let outE = qxE - qxC + qzE - qzNE;
    let outS = qxS - qxSW + qzS - qzC;

    var u = 0.0;
    if (hE > SWASH_DRY && i + 1 < nx) {
        let hm = max(0.5 * (C.x + E.x), 0.5 * hE);
        let a = 0.5 * (qxW + qxC);
        let b = 0.5 * (qxC + qxE);
        let fc = 0.5 * (qzN + qzNE);
        let fd = 0.5 * (qzC + qzE);
        let adv = max(a, 0.0) * (C.y - W.y) + min(b, 0.0) * (E.y - C.y)
                + max(fc, 0.0) * (C.y - N.y) + min(fd, 0.0) * (S.y - C.y);
        let headE = E.x + E.w;
        u = C.y - k * adv / max(hm, 0.004) - face_gravity(C, E, k) * k * (headE - headC)
            + calm * smoothstep(0.015, 0.12, min(C.x, E.x)) * (outE - outC) / max(hm, 0.004);
        let vm = 0.25 * (C.z + E.z + N.z + NE.z);
        let speed = sqrt(u * u + vm * vm);
        let hf = max(hm, 0.002);
        u /= 1.0 + dt * (g * manning * manning * speed / pow(hf, 4.0 / 3.0) + 3.0e-6 / (hf * hf));
        let cap = min(mix(SWASH_FLOW_COURANT_THIN, SWASH_FLOW_COURANT_DEEP, deep_share(hf)) / k,
                      3.2 * sqrt(g * (hf + 0.02)));
        u = clamp(u, -cap, cap);
    }

    var v = 0.0;
    if (hS > SWASH_DRY && j + 1 < nz) {
        let hm = max(0.5 * (C.x + S.x), 0.5 * hS);
        let a = 0.5 * (qzN + qzC);
        let b = 0.5 * (qzC + qzS);
        let fc = 0.5 * (qxW + qxSW);
        let fd = 0.5 * (qxC + qxS);
        let adv = max(a, 0.0) * (C.z - N.z) + min(b, 0.0) * (S.z - C.z)
                + max(fc, 0.0) * (C.z - W.z) + min(fd, 0.0) * (E.z - C.z);
        let headS = S.x + S.w;
        v = C.z - k * adv / max(hm, 0.004) - face_gravity(C, S, k) * k * (headS - headC)
            + calm * smoothstep(0.015, 0.12, min(C.x, S.x)) * (outS - outC) / max(hm, 0.004);
        let um = 0.25 * (C.y + S.y + W.y + SW.y);
        let speed = sqrt(v * v + um * um);
        let hf = max(hm, 0.002);
        v /= 1.0 + dt * (g * manning * manning * speed / pow(hf, 4.0 / 3.0) + 3.0e-6 / (hf * hf));
        let cap = min(mix(SWASH_FLOW_COURANT_THIN, SWASH_FLOW_COURANT_DEEP, deep_share(hf)) / k,
                      3.2 * sqrt(g * (hf + 0.02)));
        v = clamp(v, -cap, cap);
    }

    buf_rw0[cell] = vec4<f32>(C.x, u, v, C.w);
}

// ---------------------------------------------------------------------------
// B1 Pass 2: Continuity and offshore swell relaxation rim
// ---------------------------------------------------------------------------
@compute @workgroup_size(8, 8)
fn cs_continuity(@builtin(global_invocation_id) gid: vec3<u32>) {
    if (gid.x >= params.grid.x || gid.y >= params.grid.y) {
        return;
    }
    let i = i32(gid.x);
    let j = i32(gid.y);
    let nx = i32(params.grid.x);
    let nz = i32(params.grid.y);
    let cell = idx4(i, j);

    let C = load_ro0(i, j);
    let E = load_ro0(i + 1, j);
    let S = load_ro0(i, j + 1);
    var W = load_ro0(i - 1, j);
    var N = load_ro0(i, j - 1);
    if (i == 0) { W.y = 0.0; }
    if (j == 0) { N.z = 0.0; }

    let qxE = select(0.0, face_depth(C, E, C.y) * C.y, i + 1 < nx);
    let qxW = select(0.0, face_depth(W, C, W.y) * W.y, i > 0);
    let qzS = select(0.0, face_depth(C, S, C.z) * C.z, j + 1 < nz);
    let qzN = select(0.0, face_depth(N, C, N.z) * N.z, j > 0);

    let dt = params.timing.x;
    let dx = params.timing.y;
    let out_flux = (qxE - qxW) + (qzS - qzN);
    var s = C;
    s.x = max(C.x - (dt / dx) * out_flux, 0.0);

    let rim = params.phys.z;
    let edges = params.flags.x;
    let side_taper = params.orient.w;
    let forces_x = (edges & 3u) != 0u;
    let forces_z = (edges & 12u) != 0u;
    let dist_neg_x = (f32(i) + 0.5) * dx;
    let dist_pos_x = (f32(nx - 1 - i) + 0.5) * dx;
    let dist_neg_z = (f32(j) + 0.5) * dx;
    let dist_pos_z = (f32(nz - 1 - j) + 0.5) * dx;
    var dist_side = 1e30;
    if (forces_z && !forces_x) {
        dist_side = min(dist_neg_x, dist_pos_x);
    } else if (forces_x && !forces_z) {
        dist_side = min(dist_neg_z, dist_pos_z);
    }

    if (rim > 0.0 && edges != 0u) {
        var dist = 1e30;
        if ((edges & 1u) != 0u) { dist = min(dist, dist_neg_x); }
        if ((edges & 2u) != 0u) { dist = min(dist, dist_pos_x); }
        if ((edges & 4u) != 0u) { dist = min(dist, dist_neg_z); }
        if ((edges & 8u) != 0u) { dist = min(dist, dist_pos_z); }
        if (dist < rim) {
            let q = 1.0 - dist / rim;
            let sea = params.world.z;
            let still_depth = sea - C.w;
            let f = (1.0 - exp(-dt * 14.0 * q * q)) * smoothstep(0.1, 0.6, still_depth);
            if (f > 0.0) {
                let taper = select(1.0, swash_smootherstep(dist_side / max(side_taper, 1e-4)), side_taper > 0.0);
                let amp = params.wave.x * taper;
                var eta = 0.0;
                var vel = vec2<f32>(0.0);
                if (amp > 0.0 && still_depth > SWASH_DRY) {
                    let g = params.world.w;
                    let omega = TAU / max(params.wave.y, 0.5);
                    let c = max(sqrt(g * max(still_depth, 0.05)), 0.05);
                    let k = omega / c;
                    let p = cell_world_pos(i, j);
                    let dir_w = params.wave.zw;
                    let perp_w = vec2<f32>(-dir_w.y, dir_w.x);
                    let cy = params.orient.x;
                    let sy = params.orient.y;
                    let dir_local = vec2<f32>(dir_w.x * cy + dir_w.y * sy, -dir_w.x * sy + dir_w.y * cy);
                    let span_x = f32(params.grid.x) * dx;
                    let span_z = f32(params.grid.y) * dx;
                    let l_along = select(span_z, span_x, abs(dir_local.y) >= abs(dir_local.x));
                    let s_prop = dot(p, dir_w);
                    let s_along = dot(p, perp_w);

                    let vari = clamp(params.orient.z, 0.0, 1.0);
                    let m_max = select(0, i32(floor(0.50 * k * l_along / TAU)), vari > 0.0 && l_along > 0.0);
                    var vel_w = vec2<f32>(0.0);
                    if (m_max < 1) {
                        let phase = k * s_prop - omega * params.timing.w;
                        eta = amp * cos(phase);
                        vel_w = ((g / c) * eta) * dir_w;
                    } else {
                        let seed = bitcast<u32>(params.shift_seed.z);
                        let m1 = f32(max((m_max * 2) / 5, 1));
                        let m2 = -f32(max((m_max * 3) / 5, 1));
                        let sgn3 = select(-1.0, 1.0, swash_seed_hash(seed, 4u) < 0.5);
                        let m3 = sgn3 * f32(m_max);

                        let w0 = 1.0 - 0.35 * vari;
                        let w1 = 0.42 * vari;
                        let w2 = 0.36 * vari;
                        let w3 = 0.28 * vari;
                        let inv_rms = 1.0 / sqrt(w0 * w0 + w1 * w1 + w2 * w2 + w3 * w3);
                        let phi1 = TAU * swash_seed_hash(seed, 1u);
                        let phi2 = TAU * swash_seed_hash(seed, 2u);
                        let phi3 = TAU * swash_seed_hash(seed, 3u);

                        let ms = vec4<f32>(0.0, m1, m2, m3);
                        let fs = vec4<f32>(1.0, 0.91, 1.09, 0.83);
                        let ws = vec4<f32>(w0, w1, w2, w3) * inv_rms;
                        let phis = vec4<f32>(0.0, phi1, phi2, phi3);
                        let k_step = TAU / l_along;

                        for (var comp = 0; comp < 4; comp = comp + 1) {
                            let omega_j = omega * fs[comp];
                            let k_j = omega_j / c;
                            let k_t = ms[comp] * k_step;
                            let k_n = sqrt(max(k_j * k_j - k_t * k_t, 1e-6));
                            let phase = k_n * s_prop + k_t * s_along - omega_j * params.timing.w + phis[comp];
                            let eta_j = amp * ws[comp] * cos(phase);
                            let u_mag = (g / c) * eta_j / max(k_j, 1e-5);
                            eta += eta_j;
                            vel_w += u_mag * (k_n * dir_w + k_t * perp_w);
                        }
                    }
                    vel = vec2<f32>(vel_w.x * cy + vel_w.y * sy, -vel_w.x * sy + vel_w.y * cy);
                }
                s.x = mix(s.x, max(sea + eta - s.w, 0.0), f);
                s.y = mix(s.y, vel.x, f);
                s.z = mix(s.z, vel.y, f);
            }
        }
    }
    if (side_taper > 0.0) {
        let sponge_w = 0.45 * side_taper;
        if (dist_side < sponge_w) {
            let qs = 1.0 - dist_side / sponge_w;
            let still_depth = params.world.z - s.w;
            let fs = (1.0 - exp(-dt * 4.5 * qs * qs)) * smoothstep(0.05, 0.4, still_depth);
            if (fs > 0.0) {
                s.x = mix(s.x, max(still_depth, 0.0), fs);
                s.y = mix(s.y, 0.0, fs);
                s.z = mix(s.z, 0.0, fs);
            }
        }
    }
    buf_rw0[cell] = s;
}

// ---------------------------------------------------------------------------
// B2 Pass 1: Surface compose, bore-front detection, and roller intensity
// ---------------------------------------------------------------------------
@compute @workgroup_size(8, 8)
fn cs_surf_compose(@builtin(global_invocation_id) gid: vec3<u32>) {
    if (gid.x >= params.grid.x || gid.y >= params.grid.y) {
        return;
    }
    let i = i32(gid.x);
    let j = i32(gid.y);
    let cell = idx4(i, j);
    let dx = params.timing.y;
    let g = params.world.w;
    let break_index = params.phys.w;
    let break_thresh = break_index * BREAKER_ONSET;

    let C = load_ro0(i, j);
    if (C.x <= SWASH_DRY) {
        buf_rw0[cell] = vec4<f32>(C.w, 0.0, 0.0, 0.0);
        return;
    }
    let E = load_ro0(i + 1, j);
    let W = load_ro0(i - 1, j);
    let S = load_ro0(i, j + 1);
    let N = load_ro0(i, j - 1);

    let zC = C.x + C.w;
    var z_sum = 4.0 * zC;
    var h_sum = 4.0 * C.x;
    var w_sum = 4.0;
    if (E.x > SWASH_DRY && E.w <= zC) { z_sum += 2.0 * (E.x + E.w); h_sum += 2.0 * E.x; w_sum += 2.0; }
    if (W.x > SWASH_DRY && W.w <= zC) { z_sum += 2.0 * (W.x + W.w); h_sum += 2.0 * W.x; w_sum += 2.0; }
    if (S.x > SWASH_DRY && S.w <= zC) { z_sum += 2.0 * (S.x + S.w); h_sum += 2.0 * S.x; w_sum += 2.0; }
    if (N.x > SWASH_DRY && N.w <= zC) { z_sum += 2.0 * (N.x + N.w); h_sum += 2.0 * N.x; w_sum += 2.0; }
    let base_z = z_sum / w_sum;
    let base_h = h_sum / w_sum;

    let zx = select(zC, E.x + E.w, E.x > SWASH_DRY) - select(zC, W.x + W.w, W.x > SWASH_DRY);
    let zz = select(zC, S.x + S.w, S.x > SWASH_DRY) - select(zC, N.x + N.w, N.x > SWASH_DRY);
    let grad = vec2<f32>(zx, zz) / (2.0 * dx);
    let steep = length(grad);

    var roller_intensity = 0.0;
    var bore_speed = 0.0;
    var shift = 0.0;

    if (steep >= FRONT_SLOPE && base_h >= FRONT_WET) {
        let dir = -grad / steep;
        let off = vec2<i32>(i32(round(dir.x * 2.0)), i32(round(dir.y * 2.0)));
        let high = load_ro0(i - off.x, j - off.y);
        let low = load_ro0(i + off.x, j + off.y);
        let jump = max((high.x + high.w) - (low.x + low.w), 0.0);
        let h_high = max(high.x, 0.01);
        let ahead = max(h_high - jump, 0.0);
        let speed = dot(high.yz, dir) + sqrt(0.5 * g * ahead * (h_high + ahead) / h_high);
        let conv = dot(high.yz - low.yz, dir);
        let backwash = max(-dot(low.yz, dir), 0.0);
        let feed = low.x + min(2.0 * low.x, backwash * backwash / (2.0 * g));
        let breaker_ratio = jump / max(h_high, 0.02);
        let mccowan = smoothstep(break_thresh * 0.5, break_index, breaker_ratio);
        let swash_str = smoothstep(0.05, 0.20, jump)
                      * smoothstep(0.01, 0.07, feed)
                      * smoothstep(0.12, 0.55, conv)
                      * smoothstep(0.15, 0.7, speed);
        let strength = max(swash_str, mccowan * smoothstep(0.10, 0.45, conv));
        bore_speed = clamp(speed, 0.0, 6.0);
        let width = front_width(jump, strength, dx);
        let profile = front_profile(0.33);
        roller_intensity = strength * smoothstep(0.005, 0.06, base_h);
        shift = (0.13 * roller_intensity * min(jump, 0.45) - (1.0 - profile) * 0.02 * jump)
                * min(dx / width, 1.0);
    }

    buf_rw0[cell] = vec4<f32>(base_z + shift, max(base_h + shift, 0.0), roller_intensity, bore_speed);
}

// ---------------------------------------------------------------------------
// B2 Pass 2: Sobel slope of reconstructed surface
// ---------------------------------------------------------------------------
@compute @workgroup_size(8, 8)
fn cs_surf_slope(@builtin(global_invocation_id) gid: vec3<u32>) {
    if (gid.x >= params.grid.x || gid.y >= params.grid.y) {
        return;
    }
    let i = i32(gid.x);
    let j = i32(gid.y);
    let cell = idx4(i, j);
    let inv_8dx = 1.0 / (8.0 * params.timing.y);

    let z00 = load_ro0(i - 1, j - 1).x;
    let z10 = load_ro0(i,     j - 1).x;
    let z20 = load_ro0(i + 1, j - 1).x;
    let z01 = load_ro0(i - 1, j    ).x;
    let z21 = load_ro0(i + 1, j    ).x;
    let z02 = load_ro0(i - 1, j + 1).x;
    let z12 = load_ro0(i,     j + 1).x;
    let z22 = load_ro0(i + 1, j + 1).x;

    let sx = (z20 + 2.0 * z21 + z22 - z00 - 2.0 * z01 - z02) * inv_8dx;
    let sz = (z02 + 2.0 * z12 + z22 - z00 - 2.0 * z10 - z20) * inv_8dx;
    let c = buf_ro0[cell];
    buf_rw0[cell] = vec4<f32>(sx, sz, c.z, c.w);
}

// ---------------------------------------------------------------------------
// B2 Pass 3: Foam advection and shedding from roller, breaking, and swash tip
// ---------------------------------------------------------------------------
@compute @workgroup_size(8, 8)
fn cs_surf_foam(@builtin(global_invocation_id) gid: vec3<u32>) {
    if (gid.x >= params.grid.x || gid.y >= params.grid.y) {
        return;
    }
    let i = i32(gid.x);
    let j = i32(gid.y);
    let cell = idx4(i, j);
    let dx = params.timing.y;
    let dt = params.timing.z;
    let g = params.world.w;
    let nx = f32(params.grid.x);
    let nz = f32(params.grid.y);

    let C = load_ro0(i, j);
    let E = load_ro0(i + 1, j);
    let W = load_ro0(i - 1, j);
    let S = load_ro0(i, j + 1);
    let N = load_ro0(i, j - 1);

    let h = C.x;
    let vel = 0.5 * vec2<f32>(W.y + C.y, N.z + C.z);
    let speed = length(vel);

    let rise = -(face_depth(C, E, C.y) * C.y - face_depth(W, C, W.y) * W.y
               + face_depth(C, S, C.z) * C.z - face_depth(N, C, N.z) * N.z) / dx;
    let celerity = sqrt(g * max(h, 0.03));
    let z = C.x + C.w;
    let zx = select(z, E.x + E.w, E.x > SWASH_DRY) - select(z, W.x + W.w, W.x > SWASH_DRY);
    let zz = select(z, S.x + S.w, S.x > SWASH_DRY) - select(z, N.x + N.w, N.x > SWASH_DRY);
    let steep = length(vec2<f32>(zx, zz)) / (2.0 * dx);
    let breaking = smoothstep(0.10, 0.36, rise / celerity)
                 * smoothstep(0.10, 0.34, steep)
                 * smoothstep(0.004, 0.03, h);

    let dry_near = f32(E.x < SWASH_DRY) + f32(W.x < SWASH_DRY)
                 + f32(S.x < SWASH_DRY) + f32(N.x < SWASH_DRY);
    let tip = select(0.0, smoothstep(0.25, 0.9, speed), dry_near > 0.5 && h > SWASH_DRY && rise > 0.0);

    let surf_vel = vel * (1.0 + 0.12 * breaking);
    let uv = vec2<f32>((f32(i) + 0.5) / nx, (f32(j) + 0.5) / nz);
    let back = uv - surf_vel * dt / (dx * vec2<f32>(nx, nz));
    var f = max(sample_ro2_bilinear(back.x, back.y), vec4<f32>(0.0));

    let roller_intensity = buf_ro1[cell].z;
    let follow = 0.85 * smoothstep(0.0, 0.45, roller_intensity);
    if (roller_intensity > 0.0 && h > SWASH_DRY) {
        let cap = vec2<f32>(1.1 * params.surf.x, 0.6) * roller_intensity;
        let fill = max(cap - f.xy, vec2<f32>(0.0)) * (1.0 - exp(-dt / 0.05));
        f.x += fill.x;
        f.y += fill.y;
    }

    let div = ((C.y - W.y) + (C.z - N.z)) / dx;
    f.x *= 1.0 - (1.0 - follow) * clamp(div * dt, -0.10, 0.10) * smoothstep(0.0, 0.01, h);
    f.x += (breaking * params.surf.x * 9.0 + tip * 1.6) * dt;
    f.y += (breaking * 5.0) * dt;
    f.z += smoothstep(0.35, 1.5, speed) * smoothstep(0.6, 0.03, h) * smoothstep(SWASH_DRY, 0.01, h) * 1.1 * dt;

    let pace = (5.5 / params.surf.y) * mix(2.2, 1.0, smoothstep(0.0, 0.05, h));
    f.x = min(f.x, 2.0);
    f.x = max(f.x * exp(-dt * pace * (0.11 + 0.45 * f.x)) - 0.012 * dt, 0.0);
    f.y = max(min(f.y, 1.5) * exp(-dt / 1.6), 0.0);
    f.z = max(min(f.z, 1.0) * exp(-dt / mix(1.2, 5.0, smoothstep(0.02, 0.5, h))), 0.0);

    let climb = min(speed * speed / (2.0 * g) * 2.0 + 0.15 * breaking, 0.7);
    let prev_line = buf_ro2[cell].w;
    f.w = max(prev_line - 0.004 * dt, C.w);
    if (h > 0.004) {
        f.w = max(f.w, z + climb);
    }
    if (params.flags.z != 0u) {
        f = vec4<f32>(0.0, 0.0, 0.0, C.w);
    }
    buf_rw0[cell] = f;
}

// ---------------------------------------------------------------------------
// B2 Pass 4: Dual-phase 2.4 s drift with strain relaxation + wetness / last-wet-time mask
// ---------------------------------------------------------------------------
@compute @workgroup_size(8, 8)
fn cs_surf_drift_wet(@builtin(global_invocation_id) gid: vec3<u32>) {
    if (gid.x >= params.grid.x || gid.y >= params.grid.y) {
        return;
    }
    let i = i32(gid.x);
    let j = i32(gid.y);
    let cell = idx4(i, j);
    let wcell = idx2(i, j);
    let dx = params.timing.y;
    let dt = params.timing.z;
    let g = params.world.w;
    let nx = f32(params.grid.x);
    let nz = f32(params.grid.y);

    let C = load_ro0(i, j);
    let E = load_ro0(i + 1, j);
    let W = load_ro0(i - 1, j);
    let S = load_ro0(i, j + 1);
    let N = load_ro0(i, j - 1);

    let h = C.x;
    let vel = 0.5 * vec2<f32>(W.y + C.y, N.z + C.z);
    let rise = -(face_depth(C, E, C.y) * C.y - face_depth(W, C, W.y) * W.y
               + face_depth(C, S, C.z) * C.z - face_depth(N, C, N.z) * N.z) / dx;
    let celerity = sqrt(g * max(h, 0.03));
    let z = C.x + C.w;
    let zx = select(z, E.x + E.w, E.x > SWASH_DRY) - select(z, W.x + W.w, W.x > SWASH_DRY);
    let zz = select(z, S.x + S.w, S.x > SWASH_DRY) - select(z, N.x + N.w, N.x > SWASH_DRY);
    let steep = length(vec2<f32>(zx, zz)) / (2.0 * dx);
    let breaking = smoothstep(0.10, 0.36, rise / celerity)
                 * smoothstep(0.10, 0.34, steep)
                 * smoothstep(0.004, 0.03, h);
    let surf_vel = vel * (1.0 + 0.12 * breaking);

    let uv = vec2<f32>((f32(i) + 0.5) / nx, (f32(j) + 0.5) / nz);
    let inv_span = 1.0 / (dx * vec2<f32>(nx, nz));
    let back = uv - surf_vel * dt * inv_span;
    let reach = 0.094 * sqrt(dt * 60.0);
    let o = reach * inv_span;

    let dc = sample_ro2_bilinear(back.x, back.y);
    let de = sample_ro2_bilinear(back.x + o.x, back.y);
    let dw = sample_ro2_bilinear(back.x - o.x, back.y);
    let ds = sample_ro2_bilinear(back.x, back.y + o.y);
    let dn = sample_ro2_bilinear(back.x, back.y - o.y);

    let inv_2r = 1.0 / max(2.0 * reach, 1e-4);
    let ratio_a = foam_strain_ratio(
        1.0 - (de.x - dw.x) * inv_2r,
        -(de.y - dw.y) * inv_2r,
        -(ds.x - dn.x) * inv_2r,
        1.0 - (ds.y - dn.y) * inv_2r,
    );
    let ratio_b = foam_strain_ratio(
        1.0 - (de.z - dw.z) * inv_2r,
        -(de.w - dw.w) * inv_2r,
        -(ds.z - dn.z) * inv_2r,
        1.0 - (ds.w - dn.w) * inv_2r,
    );
    let ka = 0.8 * smoothstep(1.6, 3.0, ratio_a);
    let kb = 0.8 * smoothstep(1.6, 3.0, ratio_b);
    let avg = 0.25 * (de + dw + ds + dn);
    var d_next = dc + vec4<f32>(ka, ka, kb, kb) * (avg - dc) + vec4<f32>(surf_vel, surf_vel) * dt;
    let reset_mask = params.flags.y;
    if ((reset_mask & 1u) != 0u || params.flags.z != 0u) {
        d_next.x = 0.0;
        d_next.y = 0.0;
    }
    if ((reset_mask & 2u) != 0u || params.flags.z != 0u) {
        d_next.z = 0.0;
        d_next.w = 0.0;
    }
    buf_rw0[cell] = d_next;

    // Wetness / last-wet-time mask (exported as Rg32Float).
    let prev_wet = buf_rw1[wcell];
    if (params.flags.z != 0u) {
        if (h >= SWASH_WETNESS_THRESHOLD) {
            buf_rw1[wcell] = vec2<f32>(1.0, 0.0);
        } else {
            buf_rw1[wcell] = vec2<f32>(0.0, -1.0);
        }
    } else if (h >= SWASH_WETNESS_THRESHOLD) {
        buf_rw1[wcell] = vec2<f32>(1.0, params.surf.w);
    } else {
        buf_rw1[wcell] = vec2<f32>(damp_dry(prev_wet.x, dt, params.surf.z), prev_wet.y);
    }
}
