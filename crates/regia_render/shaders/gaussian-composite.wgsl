// SPDX-License-Identifier: MPL-2.0
struct Params { offset:vec4<f32> }
@group(0) @binding(0) var layer:texture_2d<f32>;
@group(0) @binding(1) var<uniform> p:Params;
@vertex fn vs(@builtin(vertex_index) i:u32)->@builtin(position) vec4<f32> {
    let uv=vec2<f32>(f32((i<<1u)&2u),f32(i&2u));
    return vec4<f32>(uv*2.0-vec2<f32>(1.0),0.0,1.0);
}
@fragment fn fs(@builtin(position) pixel:vec4<f32>)->@location(0) vec4<f32> {
    return textureLoad(layer,vec2<i32>(pixel.xy-p.offset.xy),0);
}
