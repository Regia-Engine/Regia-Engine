// SPDX-License-Identifier: MPL-2.0
// Original sparse brick march, Beer–Lambert integration and HG single scattering (ADR-11222).
struct Params {
    world_from_clip: mat4x4<f32>,
    eye: vec4<f32>,                 // xyz eye, w pre-exposure
    origin: vec4<f32>,              // xyz grid origin, w voxel size
    dims: vec4<u32>,                // xyz voxel dimensions, w atlas bricks per edge
    bricks: vec4<u32>,              // xyz brick dimensions, w march steps
    sun_dir: vec4<f32>,             // xyz toward sun, w HG asymmetry
    sun_rgb: vec4<f32>,
    ambient: vec4<f32>,
    albedo: vec4<f32>,              // xyz single scattering albedo, w shadow resolution
    viewport: vec4<f32>,            // xy origin, zw size
    limits: vec4<f32>,             // x far plane, y noise slice, z full-volume shadow distance
    validation_ray: vec4<f32>,     // xyz validation direction, w validation distance
}
@group(0) @binding(0) var<uniform> p: Params;
@group(0) @binding(1) var<storage, read> indices: array<u32>;
@group(0) @binding(2) var atlas: texture_3d<f32>;
@group(0) @binding(3) var shadow_out: texture_storage_3d<rgba32float, write>;
@group(0) @binding(4) var shadow_in: texture_3d<f32>;
@group(0) @binding(5) var scene_depth: texture_depth_2d;
@group(0) @binding(6) var<storage, read> noise: array<u32>;
@group(0) @binding(7) var ambient_grid: texture_3d<f32>;
@group(0) @binding(8) var<storage,read_write> validation_out: array<vec4<f32>>;

fn brick_id(b: vec3<u32>) -> u32 {return indices[b.x+p.bricks.x*(b.y+p.bricks.y*b.z)];}
fn atlas_load(id: u32, q: vec3<i32>) -> vec4<f32> {
    let a=p.dims.w;
    let i=id-1u;
    let b=vec3<u32>(i%a,(i/a)%a,i/(a*a));
    return textureLoad(atlas,vec3<i32>(b*10u)+q,0);
}
fn voxel(q: vec3<i32>) -> vec4<f32> {
    if any(q<vec3<i32>(0)) || any(q>=vec3<i32>(p.dims.xyz)) {return vec4<f32>(0.0);}
    let id=brick_id(vec3<u32>(q)/vec3<u32>(8u));
    if id==0u {return vec4<f32>(0.0);}
    return atlas_load(id,q%vec3<i32>(8)+vec3<i32>(1));
}
fn field(q: vec3<f32>) -> vec4<f32> {
    let base=vec3<i32>(floor(q));
    let f=fract(q);
    var id=0u;
    if all(base>=vec3<i32>(0)) && all(base<vec3<i32>(p.dims.xyz)) {
        id=brick_id(vec3<u32>(base)/vec3<u32>(8u));
    }
    var v=vec4<f32>(0.0);
    for(var z=0;z<2;z++) {for(var y=0;y<2;y++) {for(var x=0;x<2;x++) {
        let c=vec3<i32>(x,y,z);
        let w=select(vec3<f32>(1.0)-f,f,c==vec3<i32>(1));
        var tap=vec4<f32>(0.0);
        if id!=0u {tap=atlas_load(id,base%vec3<i32>(8)+vec3<i32>(1)+c);} else {tap=voxel(base+c);}
        v+=tap*w.x*w.y*w.z;
    }}}
    return v;
}
// Slab intersection handles parallel axes without 0*infinity NaNs.
fn interval(o: vec3<f32>, d: vec3<f32>, limit: f32) -> vec2<f32> {
    var lo=0.0; var hi=limit;
    for(var a=0;a<3;a++) {
        if abs(d[a])<1e-12 {
            if o[a]<0.0 || o[a]>=f32(p.dims[a]) {return vec2<f32>(1.0,0.0);}
        } else {
            let t0=-o[a]/d[a]; let t1=(f32(p.dims[a])-o[a])/d[a];
            lo=max(lo,min(t0,t1)); hi=min(hi,max(t0,t1));
        }
    }
    return vec2<f32>(lo,hi);
}
fn next_brick(o: vec3<f32>, d: vec3<f32>, b: vec3<u32>, t: f32, end: f32) -> f32 {
    var next=end;
    for(var a=0;a<3;a++) {if abs(d[a])>1e-12 {
        let boundary=f32(select(b[a]*8u,(b[a]+1u)*8u,d[a]>0.0));
        let exit=(boundary-o[a])/d[a];
        if exit>t {next=min(next,exit);}
    }}
    return next;
}
fn sun_transmittance(q: vec3<f32>) -> f32 {
    let d=p.sun_dir.xyz/p.origin.w;
    let span=interval(q,d,p.limits.z);
    let step=max((span.y-span.x)/128.0,p.origin.w*0.5);
    var t=span.x; var tau=0.0;
    // Fixed iteration bound even for hostile view/light input.
    for(var it=0u;it<2048u && t<span.y && tau<12.0;it++) {
        let b=vec3<u32>(clamp(floor((q+d*(t+1e-5*p.origin.w))/8.0),vec3<f32>(0.0),vec3<f32>(p.bricks.xyz)-1.0));
        let next=next_brick(q,d,b,t,span.y);
        if next<=t {break;}
        if brick_id(b)==0u {t=next;continue;}
        let dt=min(step,next-t);
        if t+dt<=t {break;}
        tau+=field(q+d*(t+0.5*dt)).x*dt; t+=dt;
    }
    return exp(-tau);
}
@compute @workgroup_size(4,4,4)
fn shadow(@builtin(global_invocation_id) id: vec3<u32>) {
    let n=u32(p.albedo.w);
    if any(id>=vec3<u32>(n)) {return;}
    let q=(vec3<f32>(id)+0.5)/f32(n)*vec3<f32>(p.dims.xyz);
    textureStore(shadow_out,vec3<i32>(id),vec4<f32>(sun_transmittance(q)));
}
fn shadow_sample(q: vec3<f32>) -> f32 {
    let n=i32(p.albedo.w);
    let uv=q/vec3<f32>(p.dims.xyz)*f32(n)-0.5;
    let base=vec3<i32>(floor(uv)); let f=fract(uv);
    var result=0.0;
    for(var z=0;z<2;z++) {for(var y=0;y<2;y++) {for(var x=0;x<2;x++) {
        let c=vec3<i32>(x,y,z);
        let w=select(vec3<f32>(1.0)-f,f,c==vec3<i32>(1));
        result+=textureLoad(shadow_in,clamp(base+c,vec3<i32>(0),vec3<i32>(n-1)),0).x*w.x*w.y*w.z;
    }}}
    return result;
}
fn ambient_sample(q: vec3<f32>) -> vec3<f32> {
    let size=vec3<i32>(textureDimensions(ambient_grid));
    let uv=q/vec3<f32>(p.dims.xyz)*vec3<f32>(size)-0.5;
    let base=vec3<i32>(floor(uv));let f=fract(uv);var value=vec3<f32>(0.0);
    for(var z=0;z<2;z++) {for(var y=0;y<2;y++) {for(var x=0;x<2;x++) {
        let c=vec3<i32>(x,y,z);let w=select(vec3<f32>(1.0)-f,f,c==vec3<i32>(1));
        value+=textureLoad(ambient_grid,clamp(base+c,vec3<i32>(0),size-1),0).xyz*w.x*w.y*w.z;
    }}}
    return value;
}
@vertex fn vs(@builtin(vertex_index) id: u32) -> @builtin(position) vec4<f32> {
    let x=f32((id<<1u)&2u); let y=f32(id&2u);
    return vec4<f32>(x*2.0-1.0,1.0-y*2.0,0.0,1.0);
}
fn integrate_ray(origin: vec3<f32>, dir: vec3<f32>, limit: f32, pixel: vec2<f32>) -> vec4<f32> {
    let o=(origin-p.origin.xyz)/p.origin.w; let d=dir/p.origin.w;
    let span=interval(o,d,limit);
    if span.y<=span.x {return vec4<f32>(0.0);}
    let g=clamp(p.sun_dir.w,-0.99,0.99);
    let cos_theta=dot(dir,p.sun_dir.xyz);
    let phase=(1.0-g*g)/(12.566370614359*pow(max(1.0+g*g-2.0*g*cos_theta,1e-6),1.5));
    let step=max((span.y-span.x)/f32(p.bricks.w),p.origin.w*0.25);
    let ix=vec2<u32>(pixel)%vec2<u32>(64u);
    let jitter=(f32(noise[ix.x+64u*ix.y])+0.5)/256.0;
    var t=span.x; var tr=1.0; var radiance=vec3<f32>(0.0);
    for(var it=0u;it<9216u && t<span.y && tr>1e-5;it++) {
        let b=vec3<u32>(clamp(floor((o+d*(t+1e-5*p.origin.w))/8.0),vec3<f32>(0.0),vec3<f32>(p.bricks.xyz)-1.0));
        let next=next_brick(o,d,b,t,span.y);
        if next<=t {break;}
        if brick_id(b)==0u {t=next;continue;}
        let dt=min(step,next-t);
        if t+dt<=t {break;}
        let q=o+d*(t+jitter*dt); let v=field(q);
        let segment=exp(-v.x*dt);
        let light=clamp(p.albedo.xyz,vec3<f32>(0.0),vec3<f32>(1.0))*(p.sun_rgb.xyz*phase*shadow_sample(q)+ambient_sample(q));
        let source=v.yzw+v.x*light;
        let weight=select(dt,(1.0-segment)/max(v.x,1e-8),v.x>1e-8);
        radiance+=tr*source*weight; tr*=segment; t+=dt;
    }
    return vec4<f32>(radiance*p.eye.w,1.0-tr);
}
@fragment fn fs(@builtin(position) pixel: vec4<f32>) -> @location(0) vec4<f32> {
    let uv=(pixel.xy-p.viewport.xy)/p.viewport.zw;
    let ndc=vec2<f32>(uv.x*2.0-1.0,1.0-uv.y*2.0);
    let depth=textureLoad(scene_depth,vec2<i32>(pixel.xy),0);
    let far4=p.world_from_clip*vec4<f32>(ndc,1.0,1.0);
    let surface4=p.world_from_clip*vec4<f32>(ndc,depth,1.0);
    let dir=normalize(far4.xyz/far4.w-p.eye.xyz);
    let limit=min(p.limits.x,length(surface4.xyz/surface4.w-p.eye.xyz));
    return integrate_ray(p.eye.xyz,dir,limit,pixel.xy);
}
@compute @workgroup_size(1)
fn validate_ray() {
    let value=integrate_ray(p.eye.xyz,normalize(p.validation_ray.xyz),p.validation_ray.w,vec2<f32>(0.5));
    validation_out[0]=vec4<f32>(value.xyz,1.0-value.w);
}
