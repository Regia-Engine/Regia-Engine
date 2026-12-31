// SPDX-License-Identifier: MPL-2.0
// Round sprites of the CPU effects path (cpu_fallback.rs). Everything comes from instance vertex
// attributes: a device that declines the GPU path may have no storage buffer in the vertex stage.

struct Sprite {
    @location(0) centre: vec4<f32>,
    @location(1) right: vec4<f32>,
    @location(2) up: vec4<f32>,
    @location(3) color: vec4<f32>,
}

struct Varying {
    @builtin(position) position: vec4<f32>,
    @location(0) at: vec2<f32>,
    @location(1) @interpolate(flat) color: vec4<f32>,
}

// Corners 0,1,2, 2,1,3 of the quad's two triangles, two bits each.
const CORNERS: u32 = 3492u;

@vertex
fn vs_sprite(@builtin(vertex_index) index: u32, sprite: Sprite) -> Varying {
    let corner = (CORNERS >> (index * 2u)) & 3u;
    let at = vec2<f32>(f32(corner & 1u), f32(corner >> 1u)) * 2.0 - 1.0;
    var out: Varying;
    out.position = sprite.centre + sprite.right * at.x + sprite.up * at.y;
    out.at = at;
    out.color = sprite.color;
    return out;
}

@fragment
fn fs_sprite(in: Varying) -> @location(0) vec4<f32> {
    let edge = clamp(1.0 - dot(in.at, in.at), 0.0, 1.0);
    return in.color * (edge * edge * (3.0 - 2.0 * edge));
}
