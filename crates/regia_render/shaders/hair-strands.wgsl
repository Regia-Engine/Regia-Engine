// SPDX-License-Identifier: MPL-2.0
#import regia::utils

// Equal-arc guide samples are in groom space. Each child keeps the same index at every LOD.
struct StrandParams {
    view_proj: mat4x4<f32>,
    model: mat4x4<f32>,
    light_proj: mat4x4<f32>,
    eye_scale: vec4<f32>,
    sun_ambient: vec4<f32>,
    light_exposure: vec4<f32>,
    viewport: vec4<f32>,
    distribution: vec4<f32>,
    fiber: vec4<f32>,
    tilt_variation: vec4<f32>,
    root: vec4<f32>,
    tip: vec4<f32>,
    counts: vec4<u32>,
}
@group(0) @binding(0) var<uniform> params: StrandParams;
@group(0) @binding(1) var<storage, read> guides: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read> neighbors: array<u32>;
@group(0) @binding(3) var<storage, read_write> children: array<vec4<f32>>;
@group(0) @binding(4) var<storage, read> points: array<vec4<f32>>;
@group(0) @binding(5) var opacity: texture_2d<f32>;
@group(0) @binding(6) var accum: texture_2d<f32>;
@group(0) @binding(7) var reveal: texture_2d<f32>;

const segments = 12u;
const samples = 13u;
const pi = 3.14159265;
fn hash(x: u32) -> u32 {
    var a = (x ^ (x >> 16u)) * 0x7feb352du;
    a = (a ^ (a >> 15u)) * 0x846ca68bu;
    return a ^ (a >> 16u);
}
fn random(x: u32) -> f32 {
    return f32(hash(x) >> 8u) / 16777216.0;
}
fn unit(v: vec3<f32>) -> vec3<f32> {
    return v * inverseSqrt(max(dot(v, v), 1e-16));
}
@compute @workgroup_size(64)
fn interpolate(@builtin(global_invocation_id) id: vec3<u32>) {
    let strand = id.x;
    if strand >= params.counts.x { return; }
    let guide = strand % params.counts.y;
    let a = guide * samples;
    let b = neighbors[guide] * samples;
    let seed = hash(strand ^ params.counts.z) ^ params.counts.w;
    let angle = random(seed) * 2.0 * pi;
    let radius = sqrt(random(seed + 1u)) * params.distribution.x;
    let blend = random(seed + 2u) * 0.48;
    var tangent = unit(guides[a + 1u].xyz - guides[a].xyz);
    if dot(tangent,tangent) < 0.5 { tangent = vec3<f32>(0,1,0); }
    let axis = select(vec3<f32>(1,0,0), vec3<f32>(0,1,0), abs(tangent.x) > 0.8);
    let normal = unit(cross(tangent, axis));
    let scatter = radius * (cos(angle) * normal + sin(angle) * cross(tangent, normal));
    for (var i = 0u; i < samples; i++) {
        let t = f32(i) / f32(segments);
        let clump = 1.0 - params.distribution.y * t * t;
        // Neighboring guides influence the length while the root stays at its authored attachment.
        let point = mix(guides[a+i], guides[b+i], t * blend * clump);
        children[strand*samples+i] = vec4<f32>(point.xyz + scatter*clump, point.w);
    }
}

struct Ribbon {
    @builtin(position) pos: vec4<f32>,
    @location(0) world: vec3<f32>,
    @location(1) tangent: vec3<f32>,
    @location(2) @interpolate(linear) edge: vec2<f32>,
    @location(3) arc: f32,
    @location(4) @interpolate(flat) strand: u32,
}
fn ribbon(vertex: u32, strand: u32, shadow: bool) -> Ribbon {
    let side = select(-1.0, 1.0, (vertex & 1u) != 0u);
    let knot = vertex/2u;
    let base = strand*samples;
    let point = points[base + knot];
    let prev = points[base + max(1u,knot)-1u];
    let next = points[base + min(segments,knot+1u)];
    let model = params.model;
    let world = (model * vec4<f32>(point.xyz,1)).xyz;
    let tangent = unit((model * vec4<f32>(next.xyz-prev.xyz,0)).xyz);
    let across = unit(cross(tangent, select(params.eye_scale.xyz-world, params.sun_ambient.xyz, shadow)));
    let proj = select_matrix(shadow);
    var clip = proj * vec4<f32>(world,1);
    let direction = proj * vec4<f32>(across,0);
    let size = select(params.viewport.xy, params.viewport.zz, shadow);
    let ndc_delta = (direction.xy*clip.w-clip.xy*direction.w) / max(clip.w*clip.w,1e-12);
    let pixel_delta = ndc_delta * (0.5*size);
    let pixels_per_meter = length(pixel_delta);
    let half_width = min(256.0, 0.5*point.w*params.eye_scale.w*pixels_per_meter);
    let edge = (half_width + 0.5) * side;
    clip = vec4<f32>(clip.xy + edge * pixel_delta / max(pixels_per_meter,1e-6) * 2.0/size * clip.w,clip.zw);
    return Ribbon(clip,world,tangent,vec2<f32>(edge,half_width),f32(knot)/f32(segments),strand);
}
fn select_matrix(shadow:bool) -> mat4x4<f32> {
    if shadow { return params.light_proj; }
    return params.view_proj;
}
@vertex fn vs_view(@builtin(vertex_index) v:u32, @builtin(instance_index) i:u32) -> Ribbon {
    return ribbon(v,i,false);
}
@vertex fn vs_light(@builtin(vertex_index) v:u32, @builtin(instance_index) i:u32) -> Ribbon {
    return ribbon(v,i,true);
}
// Length of the pixel footprint inside the physical fiber, including subpixel diameters.
fn coverage(edge:vec2<f32>) -> f32 {
    return clamp(min(edge.y,edge.x+0.5)-max(-edge.y,edge.x-0.5),0.0,1.0);
}
// Optical depth adds. Four disjoint intervals retain the order along the light ray.
@fragment fn fs_light(in:Ribbon) -> @location(0) vec4<f32> {
    let tau = -log(max(0.02,1.0-0.98*coverage(in.edge))) * params.distribution.w;
    // Chosen by comparison: the DX12 compiler rejects an output written through a run-time index.
    let bin = min(3u,u32(clamp(in.pos.z,0.0,1.0)*4.0));
    return select(vec4<f32>(0),vec4<f32>(tau),vec4<u32>(0,1,2,3) == vec4<u32>(bin));
}
fn optical_depth(world:vec3<f32>) -> f32 {
    let coord = params.light_proj * vec4<f32>(world,1);
    let uv = vec2<f32>(0.5,-0.5)*coord.xy + 0.5;
    let size = vec2<i32>(textureDimensions(opacity));
    let xy = uv * vec2<f32>(size) - 0.5;
    let lo = vec2<i32>(floor(xy));
    let f = fract(xy);
    let end = size-vec2<i32>(1);
    let a = textureLoad(opacity,clamp(lo,vec2<i32>(0),end),0);
    let b = textureLoad(opacity,clamp(lo+vec2<i32>(1,0),vec2<i32>(0),end),0);
    let c = textureLoad(opacity,clamp(lo+vec2<i32>(0,1),vec2<i32>(0),end),0);
    let d = textureLoad(opacity,clamp(lo+vec2<i32>(1,1),vec2<i32>(0),end),0);
    let bins = mix(mix(a,b,f.x),mix(c,d,f.x),f.y);
    return min(30.0,dot(bins,clamp(coord.z*4.0-vec4<f32>(0,1,2,3),vec4<f32>(0),vec4<f32>(1))));
}
fn gaussian(angle:f32,width:f32) -> f32 {
    let x = angle / width;
    return 0.39894228 * exp(-0.5*x*x) / width;
}
fn longitudinal(theta_h:f32,shift:f32,width:f32) -> f32 {
    return gaussian(theta_h-shift,width);
}
fn azimuth(phi:f32,center:f32,width:f32) -> f32 {
    let delta = phi-center;
    let wrapped = delta - 2.0*pi*floor(delta/(2.0*pi)+0.5);
    let e = exp(-abs(wrapped)/width);
    return e/(width*(1.0+e)*(1.0+e));
}
struct OitOutput { @location(0) sum:vec4<f32>, @location(1) alpha:f32 }
@fragment fn fs_view(in:Ribbon) -> OitOutput {
    let t = unit(in.tangent);
    let l = params.sun_ambient.xyz;
    let v = unit(params.eye_scale.xyz-in.world);
    let sin_i = clamp(dot(t,l),-0.9999,0.9999);
    let sin_o = clamp(dot(t,v),-0.9999,0.9999);
    let ti = asin(sin_i);
    let to = asin(sin_o);
    let half_angle = 0.5*(ti+to);
    let cos_delta = max(0.12,cos(0.5*(ti-to)));
    let lv = unit(l-t*sin_i);
    let vv = unit(v-t*sin_o);
    let phi = atan2(dot(cross(lv,vv),t),dot(lv,vv)+1e-7);
    let noise = (random(in.strand ^ params.counts.z)-0.5)*params.tilt_variation.y;
    let melanin = clamp(params.fiber.x*(1.0+noise),0.0,1.0);
    let red = params.fiber.y;
    let absorption = melanin * mix(vec3<f32>(0.419,0.697,1.37),vec3<f32>(0.187,0.4,1.05),red);
    let tilt = params.tilt_variation.x*(1.0+noise);
    let rough = max(0.045,params.fiber.z*(1.0+noise));
    let longitudinal_width = 0.035 + 0.65*rough*rough;
    let w = 0.055 + 0.7*params.fiber.w*params.fiber.w;
    let eta = sqrt(1.55*1.55-(1.0-cos_delta*cos_delta))/cos_delta;
    let m = vec3<f32>(longitudinal(half_angle,-2.0*tilt,longitudinal_width),
                       longitudinal(half_angle,tilt,0.6*longitudinal_width),
                       longitudinal(half_angle,4.0*tilt,1.7*longitudinal_width));
    var single = vec3<f32>(0);
    // Midpoint quadrature over the projected cylinder width integrates the far-field lobes.
    for (var j = 0u; j < 5u; j++) {
        let h = (f32(j)+0.5)*0.4-1.0;
        let gamma = asin(h);
        let refracted = asin(h/eta);
        let cos_i = cos(gamma)*cos_delta;
        let fresnel = 0.0465 + 0.9535*pow(1.0-cos_i,5.0);
        let trans = exp(-absorption*2.0*cos(refracted)/max(0.2,sqrt(1.0-sin_i*sin_i/(1.55*1.55))));
        let tt = (1.0-fresnel)*(1.0-fresnel)*trans;
        single += 0.2*(vec3<f32>(fresnel*m.x*azimuth(phi,-2.0*gamma,w))
                    + tt*m.y*azimuth(phi,pi+2.0*refracted-2.0*gamma,w)
                    + tt*fresnel*trans*m.z*azimuth(phi,4.0*refracted-2.0*gamma,w));
    }
    let tau = optical_depth(in.world);
    let direct = exp(-tau);
    let albedo = exp(-2.0*absorption);
    // Forward-scattered light traverses the volume with reduced extinction; repeated
    // local backscatter is summed as an attenuated geometric series.
    let forward = exp(-tau*(vec3<f32>(1)-0.72*albedo));
    let back = 0.16*albedo;
    let broad = gaussian(half_angle, sqrt(0.24+tau*longitudinal_width*longitudinal_width));
    let multiple = broad*(forward-direct + (1.0-direct)*forward*back/(vec3<f32>(1)-back*back)) / (2.0*pi);
    let dye = mix(params.root.rgb,params.tip.rgb,in.arc);
    let lit = params.light_exposure.rgb * sqrt(1.0-sin_i*sin_i) * (single*direct + multiple)
              + params.sun_ambient.w*albedo/pi;
    let radiance = clamp(lit*dye*params.light_exposure.w,vec3<f32>(0),vec3<f32>(60000));
    var exposed = radiance;
    if params.viewport.w < 0.5 {
        exposed = regia::utils::default_display_transform(min(radiance,vec3<f32>(1e4)));
        if params.viewport.w < 0.0 { exposed = regia::utils::decode_srgb(exposed); }
    }
    let alpha = params.distribution.z * (1.0-pow(max(1.0-0.98*coverage(in.edge),0.02),params.distribution.w));
    let weight = clamp(1.0/(0.2+in.pos.z*in.pos.z),0.5,4.0);
    return OitOutput(vec4<f32>(min(exposed,vec3<f32>(1000)),1)*alpha*weight,alpha);
}
@vertex fn vs_full(@builtin(vertex_index) i:u32) -> @builtin(position) vec4<f32> {
    let uv = vec2<f32>(f32((i<<1u)&2u),f32(i&2u));
    return vec4<f32>(uv*2.0-1.0,0,1);
}
@fragment fn fs_resolve(@builtin(position) coord:vec4<f32>) -> @location(0) vec4<f32> {
    let xy = vec2<i32>(coord.xy);
    let raw = textureLoad(accum,xy,0);
    let overflow = (bitcast<vec4<u32>>(raw) << vec4<u32>(1u)) >= vec4<u32>(0xff000000u);
    let sum = min(select(raw,vec4<f32>(60000),overflow),vec4<f32>(60000));
    let alpha = 1.0-textureLoad(reveal,xy,0).r;
    return vec4<f32>(sum.xyz/max(sum.w,1e-6),alpha);
}
