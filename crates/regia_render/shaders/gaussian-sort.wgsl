// SPDX-License-Identifier: Apache-2.0
// Ported from ArthurBrussee/brush @ d43bd1e6b232c4d85112bdf7ad1c317b3973915e (Apache-2.0),
// crates/brush-sort/src/kernels.rs.
// Source: https://github.com/ArthurBrussee/brush
// Copyright Brush contributors. Licensed under the Apache License, Version 2.0.
// See licenses/brush-LICENSE. Modified: bounded bin scan and portable stable local ranks.
struct Params { count:u32, groups:u32, shift:u32, pad:u32 }
@group(0) @binding(0) var<uniform> p:Params;
@group(0) @binding(1) var<storage,read> src:array<vec2<u32>>;
@group(0) @binding(2) var<storage,read_write> dst:array<vec2<u32>>;
@group(0) @binding(3) var<storage,read_write> counts:array<u32>;
var<workgroup> histogram:array<atomic<u32>,16>;
var<workgroup> local_bins:array<u32,128>;
@compute @workgroup_size(128)
fn count(@builtin(local_invocation_index) lid:u32,@builtin(workgroup_id) wg:vec3<u32>) {
    if lid<16u {atomicStore(&histogram[lid],0u);}
    workgroupBarrier();
    let i=wg.x*128u+lid;
    if i<p.count {atomicAdd(&histogram[(src[i].x>>p.shift)&15u],1u);}
    workgroupBarrier();
    if lid<16u {counts[lid*p.groups+wg.x]=atomicLoad(&histogram[lid]);}
}
@compute @workgroup_size(1)
fn scan() {
    var carry=0u;
    for(var bin=0u;bin<16u;bin++) {
        for(var group=0u;group<p.groups;group++) {
            let i=bin*p.groups+group; let n=counts[i]; counts[i]=carry; carry+=n;
        }
    }
}
@compute @workgroup_size(128)
fn scatter(@builtin(local_invocation_index) lid:u32,@builtin(workgroup_id) wg:vec3<u32>) {
    let i=wg.x*128u+lid;
    var pair=vec2<u32>(0xffffffffu,0u);
    if i<p.count {pair=src[i];}
    let bin=(pair.x>>p.shift)&15u;
    local_bins[lid]=bin;
    workgroupBarrier();
    var rank=0u;
    for(var j=0u;j<lid;j++){if local_bins[j]==bin {rank++;}}
    if i<p.count {dst[counts[bin*p.groups+wg.x]+rank]=pair;}
}
