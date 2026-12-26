// SPDX-License-Identifier: Apache-2.0
// Ported from ArthurBrussee/brush @ d43bd1e6b232c4d85112bdf7ad1c317b3973915e (Apache-2.0),
// crates/brush-render/src/kernels/{project_visible,helpers,sh}.rs.
// Source: https://github.com/ArthurBrussee/brush
// Copyright Brush contributors. Licensed under the Apache License, Version 2.0.
// See licenses/brush-LICENSE. Modified for homogeneous projection and fixed GPU records.
struct Params { vp: mat4x4<f32>, eye: vec4<f32>, size: vec4<u32>, exposure: vec4<f32> }
struct Raw { position_opacity: vec4<f32>, scale_degree: vec4<f32>, rotation: vec4<f32>, sh: array<vec4<f32>,16> }
struct Projected { center_depth: vec4<f32>, conic: vec4<f32>, color: vec4<f32>, extent: vec4<f32> }
@group(0) @binding(0) var<uniform> p: Params;
@group(0) @binding(1) var<storage,read> raw: array<Raw>;
@group(0) @binding(2) var<storage,read_write> projected: array<Projected>;
@group(0) @binding(3) var<storage,read_write> keys: array<vec2<u32>>;
// Every coefficient has a constant index: a dynamic index into a value array becomes a function
// variable with an explicit layout, which Vulkan forbids (VUID-StandaloneSpirv-None-10684).
fn color(s: Raw, direction: vec3<f32>) -> vec3<f32> {
    var v = vec3<f32>(0.0,0.0,1.0);
    if dot(direction,direction) > 1e-12 {
        let magnitude=max(max(abs(direction.x),abs(direction.y)),abs(direction.z));
        v=normalize(direction/magnitude);
    }
    let x=v.x; let y=v.y; let z=v.z;
    let fc1=x*x-y*y; let fs1=2.0*x*y;
    let f0b=-1.0925485*z; let f0c=-2.285229*z*z+0.4570458; let f1b=1.4453057*z;
    let degree=u32(s.scale_degree.w);
    var result=vec3<f32>(0.5)+s.sh[0].xyz*0.2820948;
    if degree>=1u {
        result+=s.sh[1].xyz*(-0.4886025*y);
        result+=s.sh[2].xyz*(0.4886025*z);
        result+=s.sh[3].xyz*(-0.4886025*x);
    }
    if degree>=2u {
        result+=s.sh[4].xyz*(0.54627424*fs1);
        result+=s.sh[5].xyz*(f0b*y);
        result+=s.sh[6].xyz*(0.9461747*z*z-0.31539157);
        result+=s.sh[7].xyz*(f0b*x);
        result+=s.sh[8].xyz*(0.54627424*fc1);
    }
    if degree>=3u {
        result+=s.sh[9].xyz*(-0.5900436*(x*fs1+y*fc1));
        result+=s.sh[10].xyz*(f1b*fs1);
        result+=s.sh[11].xyz*(f0c*y);
        result+=s.sh[12].xyz*(z*(1.8658817*z*z-1.119529));
        result+=s.sh[13].xyz*(f0c*x);
        result+=s.sh[14].xyz*(f1b*fc1);
        result+=s.sh[15].xyz*(-0.5900436*(x*fc1-y*fs1));
    }
    return max(result,vec3<f32>(0.0));
}
@compute @workgroup_size(128)
fn project(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i=gid.x; if i>=p.size.z{return;}
    keys[i]=vec2<u32>(0xffffffffu,i);
    projected[i]=Projected(vec4<f32>(0.0),vec4<f32>(0.0),vec4<f32>(0.0),vec4<f32>(0.0));
    let s=raw[i]; let c=p.vp*vec4<f32>(s.position_opacity.xyz,1.0);
    if c.w<=1e-6 || s.position_opacity.w<1.0/255.0{return;}
    if any((bitcast<vec4<u32>>(c)<<vec4<u32>(1u))>=vec4<u32>(0xff000000u)){return;}
    let ndc=c.xyz/c.w;
    if ndc.z<0.0 || ndc.z>1.0{return;}
    let mt=transpose(p.vp);
    let dx=(mt[0].xyz-mt[3].xyz*ndc.x)*(f32(p.size.x)*0.5/c.w);
    let dy=(mt[1].xyz-mt[3].xyz*ndc.y)*(-f32(p.size.y)*0.5/c.w);
    let q=s.rotation; let x=q.x; let y=q.y; let z=q.z; let w=q.w;
    let r=mat3x3<f32>(
        vec3<f32>(1.0-2.0*(y*y+z*z),2.0*(x*y+z*w),2.0*(x*z-y*w)),
        vec3<f32>(2.0*(x*y-z*w),1.0-2.0*(x*x+z*z),2.0*(y*z+x*w)),
        vec3<f32>(2.0*(x*z+y*w),2.0*(y*z-x*w),1.0-2.0*(x*x+y*y)));
    let a=(transpose(r)*dx)*s.scale_degree.xyz;
    let b=(transpose(r)*dy)*s.scale_degree.xyz;
    let xx=dot(a,a)+0.3; let xy=dot(a,b); let yy=dot(b,b)+0.3;
    let det=xx*yy-xy*xy;
    if !(det>0.0 && det<3.4e38){return;}
    let power=log(255.0*s.position_opacity.w);
    let extent=sqrt(2.0*power*vec2<f32>(xx,yy));
    let center=vec2<f32>(ndc.x*0.5+0.5,0.5-ndc.y*0.5)*vec2<f32>(p.size.xy);
    if any(center+extent<vec2<f32>(0.0)) || any(center-extent>vec2<f32>(p.size.xy)){return;}
    projected[i]=Projected(vec4<f32>(center,ndc.z,s.position_opacity.w),vec4<f32>(yy,-xy,xx,0.0)/det,
        vec4<f32>(color(s,s.position_opacity.xyz-p.eye.xyz)*p.exposure.x,0.0),vec4<f32>(extent,0.0,0.0));
    keys[i]=vec2<u32>(bitcast<u32>(max(ndc.z,0.0)),i);
}
