// SPDX-License-Identifier: Apache-2.0
// Ported from ArthurBrussee/brush @ d43bd1e6b232c4d85112bdf7ad1c317b3973915e (Apache-2.0),
// crates/brush-render/src/kernels/rasterize.rs.
// Source: https://github.com/ArthurBrussee/brush
// Copyright Brush contributors. Licensed under the Apache License, Version 2.0.
// See licenses/brush-LICENSE. Modified: 8x8 tiles, bounded candidate stream and opaque depth.
struct Params { vp:mat4x4<f32>, eye:vec4<f32>, size:vec4<u32>, exposure:vec4<f32> }
struct Projected { center_depth:vec4<f32>, conic:vec4<f32>, color:vec4<f32>, extent:vec4<f32> }
@group(0) @binding(0) var<uniform> p:Params;
@group(0) @binding(1) var<storage,read> projected:array<Projected>;
@group(0) @binding(2) var<storage,read> keys:array<vec2<u32>>;
@group(0) @binding(3) var depth:texture_depth_2d;
@group(0) @binding(4) var output:texture_storage_2d<rgba32float,write>;
var<workgroup> batch:array<Projected,64>;
var<workgroup> batch_count:u32;
@compute @workgroup_size(8,8)
fn raster(@builtin(global_invocation_id) gid:vec3<u32>,@builtin(local_invocation_index) lid:u32,@builtin(workgroup_id) tile:vec3<u32>) {
    let inside=all(gid.xy<p.size.xy);
    let pixel=vec2<f32>(gid.xy)+vec2<f32>(0.5);
    var mesh_depth=0.0;
    if inside {mesh_depth=textureLoad(depth,vec2<i32>(gid.xy)+vec2<i32>(p.exposure.yz),0);}
    var t=1.0;var rgb=vec3<f32>(0.0);var done=!inside;
    for(var start=0u;start<p.size.z;start+=64u) {
        workgroupBarrier();
        if start+lid<p.size.z {
            let s=projected[keys[start+lid].y];
            let lo=vec2<f32>(tile.xy*8u);let hi=lo+vec2<f32>(8.0);
            let outside=any(s.center_depth.xy+s.extent.xy<lo) || any(s.center_depth.xy-s.extent.xy>hi);
            let opacity=select(s.center_depth.w,0.0,outside);
            batch[lid]=Projected(vec4<f32>(s.center_depth.xyz,opacity),s.conic,s.color,s.extent);
        }
        workgroupBarrier();
        // Compact in sorted order so pixels visit only ellipses overlapping this tile.
        if lid==0u {
            var kept=0u;
            for(var j=0u;j<min(64u,p.size.z-start);j++) {
                if batch[j].center_depth.w>0.0 {batch[kept]=batch[j];kept++;}
            }
            batch_count=kept;
        }
        workgroupBarrier();
        for(var j=0u;j<batch_count;j++) {
            if done {break;}
            let s=batch[j];
            if s.center_depth.w<=0.0 || s.center_depth.z>mesh_depth {continue;}
            let d=pixel-s.center_depth.xy;
            let sigma=0.5*(s.conic.x*d.x*d.x+s.conic.z*d.y*d.y)+s.conic.y*d.x*d.y;
            let alpha=min(0.999,s.center_depth.w*exp(-sigma));
            if sigma>=0.0 && alpha>=1.0/255.0 {
                let next=t*(1.0-alpha);
                if next<=1e-4 {done=true;} else {rgb+=s.color.xyz*(alpha*t);t=next;}
            }
        }
    }
    if inside {textureStore(output,vec2<i32>(gid.xy),vec4<f32>(rgb,1.0-t));}
}
