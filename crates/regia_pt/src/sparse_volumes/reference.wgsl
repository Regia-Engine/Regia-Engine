// SPDX-License-Identifier: MPL-2.0
// Original GPU ratio tracking, Novák et al. 2014/2018 (ADR-11222).
struct ReferenceParams {
    dims: vec4<u32>,
    origin: vec4<f32>,
    ray: vec4<f32>,
    settings: vec4<u32>,
    extinction: vec4<f32>,
    toward_sun: vec4<f32>,
    sun_rgb: vec4<f32>,
    albedo: vec4<f32>,
}
@group(0) @binding(0) var<uniform> p: ReferenceParams;
@group(0) @binding(1) var<storage,read> dense: array<f32>;
@group(0) @binding(2) var<storage,read_write> result: array<vec4<f32>>;
fn load(q: vec3<i32>) -> f32 {
    if any(q<vec3<i32>(0)) || any(q>=vec3<i32>(p.dims.xyz)) {return 0.0;}
    return dense[u32(q.x)+p.dims.x*(u32(q.y)+p.dims.y*u32(q.z))];
}
fn density(pos: vec3<f32>) -> f32 {
    let base=vec3<i32>(floor(pos));let f=fract(pos);var rho=0.0;
    for(var z=0;z<2;z++) {for(var y=0;y<2;y++) {for(var x=0;x<2;x++) {
        let c=vec3<i32>(x,y,z);let w=select(vec3<f32>(1.0)-f,f,c==vec3<i32>(1));
        rho+=load(base+c)*w.x*w.y*w.z;
    }}}
    return rho;
}
fn random(state: ptr<function,u32>) -> f32 {
    // PCG RXS-M-XS output permutation of a 32-bit LCG, O'Neill 2014.
    *state=(*state)*747796405u+2891336453u;
    let word=(((*state)>>(((*state)>>28u)+4u))^(*state))*277803737u;
    let bits=(word>>22u)^word;
    return (f32(bits>>9u)+0.5)/8388608.0;
}
@compute @workgroup_size(64)
fn trace(@builtin(global_invocation_id) id: vec3<u32>) {
    if id.x>=p.settings.x {return;}
    let o=p.origin.xyz;let d=p.ray.xyz;
    var enter=0.0;var exit=p.ray.w;
    // Include the zero-border interpolation footprint, unlike the brick skipper.
    for(var a=0;a<3;a++) {
        if abs(d[a])<1e-12 {
            if o[a]< -1.0 || o[a]>f32(p.dims[a]) {result[id.x]=vec4<f32>(1.0,0.0,0.0,0.0);return;}
        } else {
            let t0=(-1.0-o[a])/d[a];let t1=(f32(p.dims[a])-o[a])/d[a];
            enter=max(enter,min(t0,t1));exit=min(exit,max(t0,t1));
        }
    }
    if exit<=enter || p.extinction.x<=0.0 {result[id.x]=vec4<f32>(1.0,0.0,0.0,0.0);return;}
    var rng=(id.x+1u)*1597334677u+p.settings.y;
    var t=enter;var tr=1.0;
    for(var i=0u;i<65536u;i++) {
        t+=-log(1.0-random(&rng))/p.extinction.x;
        if t>=exit {break;}
        tr*=max(0.0,1.0-density(o+d*t)/p.extinction.x);
        if tr==0.0 {break;}
    }
    var radiance=vec3<f32>(0.0);
    // Delta-track the first real collision; evaluate its direct sun with ratio tracking.
    if p.settings.z!=0u {
        var distance=enter;
        for(var collision=0u;collision<65536u;collision++) {
            distance+=-log(1.0-random(&rng))/p.extinction.x;
            if distance>=exit {break;}
            let q=o+d*distance;
            if random(&rng)>density(q)/p.extinction.x {continue;}
            let sun_d=p.toward_sun.xyz/p.extinction.y;
            var sun_exit=p.extinction.z;
            for(var a=0;a<3;a++) {if abs(sun_d[a])>1e-12 {
                let t0=(-1.0-q[a])/sun_d[a];let t1=(f32(p.dims[a])-q[a])/sun_d[a];
                sun_exit=min(sun_exit,max(t0,t1));
            }}
            var shadow_t=0.0;var shadow_tr=1.0;
            for(var shadow=0u;shadow<65536u;shadow++) {
                shadow_t+=-log(1.0-random(&rng))/p.extinction.x;
                if shadow_t>=sun_exit {break;}
                shadow_tr*=max(0.0,1.0-density(q+sun_d*shadow_t)/p.extinction.x);
                if shadow_tr==0.0 {break;}
            }
            let cos_theta=dot(normalize(d),p.toward_sun.xyz);
            let g=p.toward_sun.w;
            let phase=(1.0-g*g)/(12.566370614359*pow(1.0+g*g-2.0*g*cos_theta,1.5));
            radiance=p.albedo.xyz*p.sun_rgb.xyz*phase*shadow_tr;
            break;
        }
    }
    result[id.x]=vec4<f32>(tr,radiance);
}
