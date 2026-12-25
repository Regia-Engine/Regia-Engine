// SPDX-License-Identifier: MPL-2.0
// Underwater particulates (marine snow): instanced camera-facing quads wrapped in a box around
// the eye, lit by downwelling sun and sky light through the water column and attenuated by
// Beer-Lambert transmittance. Sun shafts live solely in `regia_terrain::water_body`
// (`caustics_gpu.rs` / `water_body.wgsl`, ADR-2432 / ADR-16507) so there is one shaft pass.
// The CPU mirror `particulate_at` in `underwater_optics.rs` follows this shader step for step.

struct Optics {
    // xyz eye, w animation time (s, wrapped).
    eye: vec4<f32>,
    // xyz camera right, w tan(fov/2) * aspect.
    right: vec4<f32>,
    // xyz camera up, w tan(fov/2).
    up: vec4<f32>,
    // xyz unit direction toward the sun inside the water (refracted), w output exposure scale.
    beam: vec4<f32>,
    // rgb sun illuminance * colour (lux), w surface height (m).
    sun: vec4<f32>,
    // rgb extinction (1/m), w unused.
    extinction: vec4<f32>,
    // rgb ambient irradiance under the surface (lux), w unused.
    ambient: vec4<f32>,
    // x count, y size (m), z radius (m), w albedo.
    particles: vec4<f32>,
    // xyz drift (m/s), w seed.
    drift: vec4<f32>,
    view_proj: mat4x4<f32>,
};

@group(0) @binding(0) var<uniform> u: Optics;

const PI: f32 = 3.14159265;

fn pcg(v: u32) -> u32 {
    let state = v * 747796405u + 2891336453u;
    let word = ((state >> ((state >> 28u) + 4u)) ^ state) * 277803737u;
    return (word >> 22u) ^ word;
}

fn unit_from(h: u32) -> f32 {
    return f32(h >> 8u) / 16777216.0;
}

struct SnowOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) corner: vec2<f32>,
    @location(1) color: vec4<f32>,
};

fn hash_unit(i: u32, k: u32) -> f32 {
    return unit_from(pcg(i * 4u + k + bitcast<u32>(i32(u.drift.w)) * 1664525u));
}

fn wrap_box(v: f32, box_size: f32) -> f32 {
    return v - box_size * floor(v / box_size);
}

@vertex
fn vs_particulates(@builtin(vertex_index) vi: u32, @builtin(instance_index) ii: u32) -> SnowOut {
    var out: SnowOut;
    let radius = u.particles.z;
    let box_size = 2.0 * radius;
    let h = vec4<f32>(hash_unit(ii, 0u), hash_unit(ii, 1u), hash_unit(ii, 2u), hash_unit(ii, 3u));
    let base = h.xyz * box_size + u.drift.xyz * u.eye.w;
    let rel = base - u.eye.xyz;
    let local = vec3<f32>(
        wrap_box(rel.x + radius, box_size) - radius,
        wrap_box(rel.y + radius, box_size) - radius,
        wrap_box(rel.z + radius, box_size) - radius,
    );
    let world = u.eye.xyz + local;
    let dist = length(local);
    var fade = (1.0 - smoothstep(0.55 * radius, radius, dist)) * smoothstep(0.15, 0.45, dist);
    let below = u.sun.w - world.y;
    if (below < 0.0) {
        fade = 0.0;
    }
    var corners = array<vec2<f32>, 6>(
        vec2<f32>(-1.0, -1.0), vec2<f32>(1.0, -1.0), vec2<f32>(1.0, 1.0),
        vec2<f32>(-1.0, -1.0), vec2<f32>(1.0, 1.0), vec2<f32>(-1.0, 1.0),
    );
    let c = corners[vi % 6u];
    let size = u.particles.y * (0.6 + 0.8 * h.w);
    let corner_pos = world + (u.right.xyz * c.x + u.up.xyz * c.y) * size;
    out.pos = u.view_proj * vec4<f32>(corner_pos, 1.0);
    out.corner = c;
    let ext = u.extinction.xyz;
    let down = select(0.0, max(below, 0.0) / max(u.beam.y, 1e-3), u.beam.y > 1e-3);
    let sun_in = u.sun.xyz * exp(-ext * down) * max(u.beam.y, 0.0);
    let amb_in = u.ambient.xyz * exp(-ext * max(below, 0.0));
    let radiance = (sun_in + amb_in) * (u.particles.w / PI);
    let trans = exp(-ext * dist);
    let alpha = fade * (trans.x + trans.y + trans.z) / 3.0;
    out.color = vec4<f32>(radiance * trans * fade * u.beam.w, alpha);
    if (fade <= 0.0) {
        out.pos = vec4<f32>(0.0, 0.0, -1.0, 1.0);
    }
    return out;
}

@fragment
fn fs_particulates(in: SnowOut) -> @location(0) vec4<f32> {
    let r = length(in.corner);
    let shape = 1.0 - smoothstep(0.35, 1.0, r);
    if (shape <= 0.0) {
        discard;
    }
    return vec4<f32>(in.color.rgb * shape, in.color.a * shape);
}
