// SPDX-License-Identifier: MPL-2.0
// World displacement field (ADR-16462): the one function every consumer (terrain, water bodies,
// lava, grass) evaluates per wave. `WorldField::sample` in `world_displacement.rs` is its CPU
// mirror, operation for operation. Each consumer copies the text between the markers below
// verbatim; a unit test keeps every copy byte-identical to this file.
//
// @world-wave-begin
// One radial wave of the world displacement field at world `xz`: a bell across the crest line,
// h = amp * (1 - u^2)^2 with u = (|xz - center| - radius) / half_width, zero for |u| >= 1.
// Returns (h, dh/dx, dh/dz). `radius` and `amp` are the wave's front radius and height at the
// tick being drawn (the CPU evaluates the ramps); `amp == 0` is off. The gradient is zero at the
// center itself, where the ring's direction is undefined.
fn world_wave_term(xz: vec2<f32>, center: vec2<f32>, radius: f32, amp: f32, half_width: f32) -> vec3<f32> {
    if (amp == 0.0 || half_width <= 0.0) {
        return vec3<f32>(0.0);
    }
    let dx = xz.x - center.x;
    let dz = xz.y - center.y;
    let dist = sqrt(dx * dx + dz * dz);
    let u = (dist - radius) / half_width;
    if (abs(u) >= 1.0) {
        return vec3<f32>(0.0);
    }
    let s = 1.0 - u * u;
    let h = amp * s * s;
    let dh = -4.0 * amp * u * s / half_width;
    var k = 0.0;
    if (dist > 0.000001) {
        k = dh / dist;
    }
    return vec3<f32>(h, dx * k, dz * k);
}
// @world-wave-end
