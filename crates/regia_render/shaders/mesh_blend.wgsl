// SPDX-License-Identifier: MIT
// Portions ported from Wicked Engine (https://github.com/turanszkij/WickedEngine, commit d801e9eab2),
// Copyright (c) 2026 Turánszki János, MIT licence.
// shaders/mesh_blend_prepareCS.hlsl, shaders/mesh_blend_expandCS.hlsl, shaders/mesh_blendPS.hlsl,
// rewritten in WGSL. The resolve keeps the source colour where there is no edge (ADR-16524).
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND,
// EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
// MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT.
// IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
// DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR
// OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE
// OR OTHER DEALINGS IN THE SOFTWARE.

struct IdUniform {
    view_proj: mat4x4<f32>,
    model: mat4x4<f32>,
    packed: u32,
    _pad0: u32,
    _pad1: u32,
    _pad2: u32,
}

struct MeshBlendParams {
    size_x: u32,
    size_y: u32,
    step: u32,
    depth_gate: f32,
}

struct VisParams {
    capacity: u32,
    _pad0: u32,
    _pad1: u32,
    _pad2: u32,
}

@group(0) @binding(0) var<uniform> id_params: IdUniform;
@group(0) @binding(1) var<uniform> params: MeshBlendParams;
@group(0) @binding(2) var ids: texture_2d<u32>;
@group(0) @binding(3) var depth_tex: texture_depth_2d;
@group(0) @binding(4) var edge_in: texture_2d<u32>;
@group(0) @binding(5) var edge_out: texture_storage_2d<r32uint, write>;
@group(0) @binding(6) var color_tex: texture_2d<f32>;
@group(0) @binding(7) var edges: texture_2d<u32>;
@group(0) @binding(8) var vis_ids: texture_2d<u32>;
@group(0) @binding(9) var<storage, read> clusters: array<vec2<u32>>;
@group(0) @binding(10) var<storage, read> packed_table: array<u32>;
@group(0) @binding(11) var out_ids: texture_storage_2d<r32uint, write>;
@group(0) @binding(12) var<uniform> vis_params: VisParams;
@group(0) @binding(13) var scratch_tex: texture_2d<f32>;

const NEI_X: array<i32, 8> = array<i32, 8>(1, -1, 0, 0, 1, 1, -1, -1);
const NEI_Y: array<i32, 8> = array<i32, 8>(0, 0, 1, -1, 1, -1, 1, -1);
const INVALID: i32 = 0x7fffffff;

fn obj(p: u32) -> u32 {
    return p & 0x00ffffffu;
}

fn wid(p: u32) -> u32 {
    return p >> 24u;
}

fn pack_coord(x: u32, y: u32) -> u32 {
    return (x + 1u) | ((y + 1u) << 16u);
}

fn close_depth(a: f32, b: f32) -> bool {
    let scale = max(max(abs(a), abs(b)), 0.0001);
    return abs(a - b) <= params.depth_gate * scale;
}

fn inside(x: i32, y: i32) -> bool {
    return x >= 0 && y >= 0 && x < i32(params.size_x) && y < i32(params.size_y);
}

fn edge_d2(px: i32, py: i32, edge: u32) -> i32 {
    if (edge == 0u || !inside(px, py)) {
        return INVALID;
    }
    let ex = i32(edge & 0xffffu) - 1;
    let ey = i32(edge >> 16u) - 1;
    if (!inside(ex, ey)) {
        return INVALID;
    }
    let here = textureLoad(ids, vec2<i32>(px, py), 0).r;
    let there = textureLoad(ids, vec2<i32>(ex, ey), 0).r;
    if (obj(there) == obj(here)) {
        return INVALID;
    }
    let dx = ex - px;
    let dy = ey - py;
    let d2 = dx * dx + dy * dy;
    let fall = i32(min(max(wid(here), wid(there)), 16u));
    if (fall <= 0 || d2 > fall * fall) {
        return INVALID;
    }
    return d2;
}

struct IdVsOut {
    @builtin(position) clip: vec4<f32>,
}

@vertex
fn vs_id(@location(0) position: vec3<f32>) -> IdVsOut {
    // Same clip reconstruction as the forward pass: an affine model keeps w at 1.
    let world = (id_params.model * vec4<f32>(position, 1.0)).xyz;
    return IdVsOut(id_params.view_proj * vec4<f32>(world, 1.0));
}

@fragment
fn fs_id(_in: IdVsOut) -> @location(0) u32 {
    return id_params.packed;
}

struct FullOut {
    @builtin(position) pos: vec4<f32>,
}

@vertex
fn vs_full(@builtin(vertex_index) i: u32) -> FullOut {
    let p = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    return FullOut(vec4<f32>(p * 2.0 - 1.0, 0.0, 1.0));
}

@compute @workgroup_size(8, 8, 1)
fn cs_prepare(@builtin(global_invocation_id) gid: vec3<u32>) {
    let x = i32(gid.x);
    let y = i32(gid.y);
    if (!inside(x, y)) {
        return;
    }
    let here = textureLoad(ids, vec2<i32>(x, y), 0).r;
    let here_d = textureLoad(depth_tex, vec2<i32>(x, y), 0);
    var found = 0u;
    for (var n = 0u; n < 8u; n = n + 1u) {
        if (found != 0u) {
            continue;
        }
        let nx = x + NEI_X[n];
        let ny = y + NEI_Y[n];
        if (!inside(nx, ny)) {
            continue;
        }
        let there = textureLoad(ids, vec2<i32>(nx, ny), 0).r;
        if (obj(there) == obj(here)) {
            continue;
        }
        let nd = textureLoad(depth_tex, vec2<i32>(nx, ny), 0);
        if (!close_depth(here_d, nd)) {
            continue;
        }
        if (max(wid(here), wid(there)) == 0u) {
            continue;
        }
        found = pack_coord(u32(nx), u32(ny));
    }
    textureStore(edge_out, vec2<i32>(x, y), vec4<u32>(found, 0u, 0u, 0u));
}

@compute @workgroup_size(8, 8, 1)
fn cs_expand(@builtin(global_invocation_id) gid: vec3<u32>) {
    let x = i32(gid.x);
    let y = i32(gid.y);
    if (!inside(x, y)) {
        return;
    }
    let step = i32(params.step);
    var best = textureLoad(edge_in, vec2<i32>(x, y), 0).r;
    var best_d2 = edge_d2(x, y, best);
    if (best_d2 == INVALID) {
        best = 0u;
    }
    for (var n = 0u; n < 8u; n = n + 1u) {
        let sx = x + NEI_X[n] * step;
        let sy = y + NEI_Y[n] * step;
        if (!inside(sx, sy)) {
            continue;
        }
        let cand = textureLoad(edge_in, vec2<i32>(sx, sy), 0).r;
        let d2 = edge_d2(x, y, cand);
        if (d2 < best_d2) {
            best = cand;
            best_d2 = d2;
        }
    }
    textureStore(edge_out, vec2<i32>(x, y), vec4<u32>(best, 0u, 0u, 0u));
}

@fragment
fn fs_blend(in: FullOut) -> @location(0) vec4<f32> {
    let pix = vec2<i32>(in.pos.xy);
    let src = textureLoad(color_tex, pix, 0);
    if (!inside(pix.x, pix.y)) {
        return src;
    }
    let edge = textureLoad(edges, pix, 0).r;
    let d2 = edge_d2(pix.x, pix.y, edge);
    if (d2 == INVALID) {
        return src;
    }
    let ex = i32(edge & 0xffffu) - 1;
    let ey = i32(edge >> 16u) - 1;
    let here = textureLoad(ids, pix, 0).r;
    let there = textureLoad(ids, vec2<i32>(ex, ey), 0).r;
    let fall = f32(min(max(wid(here), wid(there)), 16u));
    let dist = sqrt(f32(d2));
    let w = clamp(0.5 - dist / fall, 0.0, 1.0);
    if (w <= 0.0) {
        return src;
    }
    let here_id = obj(here);
    let there_id = obj(there);
    let mx = pix.x + 2 * (ex - pix.x);
    let my = pix.y + 2 * (ey - pix.y);
    var sample_color = textureLoad(color_tex, vec2<i32>(ex, ey), 0);
    if (inside(mx, my)) {
        let mid = obj(textureLoad(ids, vec2<i32>(mx, my), 0).r);
        if (mid == there_id && mid != here_id) {
            sample_color = textureLoad(color_tex, vec2<i32>(mx, my), 0);
        }
    }
    return src * (1.0 - w) + sample_color * w;
}

@fragment
fn fs_copy(in: FullOut) -> @location(0) vec4<f32> {
    return textureLoad(scratch_tex, vec2<i32>(in.pos.xy), 0);
}

@compute @workgroup_size(8, 8, 1)
fn cs_from_vis(@builtin(global_invocation_id) gid: vec3<u32>) {
    let x = i32(gid.x);
    let y = i32(gid.y);
    if (!inside(x, y)) {
        return;
    }
    let vis = textureLoad(vis_ids, vec2<i32>(x, y), 0).r;
    if (vis == 0xffffffffu) {
        return;
    }
    let cluster_index = (vis >> 31u) * vis_params.capacity + ((vis >> 7u) & 0x00ffffffu);
    if (cluster_index >= arrayLength(&clusters)) {
        return;
    }
    let inst = clusters[cluster_index].x;
    if (inst >= arrayLength(&packed_table)) {
        return;
    }
    let packed = packed_table[inst];
    textureStore(out_ids, vec2<i32>(x, y), vec4<u32>(packed, 0u, 0u, 0u));
}
