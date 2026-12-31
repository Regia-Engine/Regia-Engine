// SPDX-License-Identifier: MPL-2.0
// The picture maps of the shallow-water window (spec 148 § 13): what the draw reads instead of the solver's
// cells. One dispatch per simulated frame writes, texel for cell,
//   surface: the water surface above the datum (m), the signed water depth (m), velocity along X and Z (m/s);
//   detail:  the slope of the surface along X and Z, the foam density, the distance to the water
//   beside dry ground in cells, or negative optical load in the water.
// Dry ground next to water gets the level of that water, so the depth passes through 0 between two cells and the
// waterline is a line inside a cell, not the edge of one. Ground far from water has the depth -1.

struct ShallowMap {
    // cells per side, 1 = start the foam from nothing, cells the window moved since the last map on X and Z
    grid: vec4<i32>,
    // cell side (m), seconds since the last map, share of the foam that stays, foam added per second
    step: vec4<f32>,
    // suspended layer present, optical load per volume fraction, unused
    sediment: vec4<f32>,
}

@group(0) @binding(0) var<uniform> map: ShallowMap;
@group(0) @binding(1) var<storage, read> cells: array<vec4<f32>>;
@group(0) @binding(2) var history: texture_2d<f32>;
@group(0) @binding(3) var surface_out: texture_storage_2d<rgba32float, write>;
@group(0) @binding(4) var detail_out: texture_storage_2d<rgba16float, write>;

@group(0) @binding(5) var<storage, read> deposits: array<vec4<f32>>;

const GRAVITY: f32 = 9.81;
// A cell with less water than this is dry (Rust: `DRY_DEPTH`).
const DRY: f32 = 1.0e-4;
// A cell with this much water shows its own level alone (m).
const FILM: f32 = 0.01;
// Dry cells take the level of water up to this many cells away.
const REACH: i32 = 3;
const NO_WATER: f32 = -1.0;
const MAX_SLOPE: f32 = 1.5;

fn inside(i: vec2<i32>) -> bool {
    return all(i >= vec2<i32>(0)) && all(i < vec2<i32>(map.grid.x));
}

fn cell_at(i: vec2<i32>) -> vec4<f32> {
    let c = clamp(i, vec2<i32>(0), vec2<i32>(map.grid.x - 1));
    let index = u32(c.y * map.grid.x + c.x);
    let water = cells[index];
    if (map.sediment.x > 0.0) {
        // Move the pictured bed while keeping the free surface in place. A cut in a dry
        // cell must not create water.
        let offset = deposits[index].z;
        if (offset != 0.0) {
            let depth = select(0.0, max(water.y - offset, 0.0), water.y > DRY);
            return vec4<f32>(water.x + offset, depth, water.zw);
        }
    }
    return water;
}

struct Near {
    // surface, signed depth and velocity
    water: vec4<f32>,
    // distance to the waterline (cells)
    away: f32,
}

// The water at a cell, or beside it.
fn water_near(i: vec2<i32>) -> Near {
    let c = cell_at(i);
    let wet = smoothstep(DRY, FILM, c.y);
    if (wet >= 1.0) {
        return Near(vec4<f32>(c.x + c.y, c.y, c.z, c.w), 0.0);
    }
    var away = f32(REACH);
    var total = 0.0;
    var level = 0.0;
    var flow = vec2<f32>(0.0);
    for (var z = -REACH; z <= REACH; z = z + 1) {
        for (var x = -REACH; x <= REACH; x = x + 1) {
            let o = vec2<i32>(x, z);
            if ((x == 0 && z == 0) || !inside(i + o)) {
                continue;
            }
            let n = cell_at(i + o);
            let full = smoothstep(DRY, FILM, n.y);
            if (full > 0.0) {
                // The waterline on the way to that water: where its depth and the rise of this ground above it meet
                // in a straight slope. On ground below that water it is one cell short of the water's cell, less
                // while that cell fills, so the distance has no jump when a cell gets wet.
                let far = sqrt(f32(x * x + z * z));
                let rise = max(c.x - (n.x + n.y), 0.0);
                away = min(away, max(far * rise / (rise + n.y), far - full));
            }
            let weight = full / f32(x * x + z * z);
            total = total + weight;
            level = level + weight * (n.x + n.y);
            flow = flow + weight * n.zw;
        }
    }
    var around = vec4<f32>(c.x + NO_WATER, NO_WATER, 0.0, 0.0);
    if (total > 0.0) {
        level = level / total;
        flow = flow / total;
        // Water that stands higher than this ground has not arrived yet: its surface comes down to the ground here.
        around = vec4<f32>(min(level, c.x), clamp(level - c.x, -0.9, 0.0), flow.x, flow.y);
    }
    return Near(mix(around, vec4<f32>(c.x + c.y, c.y, c.z, c.w), wet), away * (1.0 - wet));
}

fn surface_or(i: vec2<i32>, own: f32) -> f32 {
    if (!inside(i)) {
        return own;
    }
    let n = water_near(i).water;
    return select(n.x, own, n.y <= -0.95);
}

// Foam of the last map at a position in its cells.
fn foam_before(at: vec2<f32>) -> f32 {
    let last = f32(map.grid.x - 1);
    if (map.grid.y == 1 || any(at < vec2<f32>(0.0)) || any(at > vec2<f32>(last))) {
        return 0.0;
    }
    let base = vec2<i32>(min(floor(at), vec2<f32>(last - 1.0)));
    let f = at - vec2<f32>(base);
    let a = textureLoad(history, base, 0).z;
    let b = textureLoad(history, base + vec2<i32>(1, 0), 0).z;
    let c = textureLoad(history, base + vec2<i32>(0, 1), 0).z;
    let d = textureLoad(history, base + vec2<i32>(1, 1), 0).z;
    return mix(mix(a, b, f.x), mix(c, d, f.x), f.y);
}

@compute @workgroup_size(8, 8, 1)
fn cs_shallow_map(@builtin(global_invocation_id) id: vec3<u32>) {
    let i = vec2<i32>(id.xy);
    if (!inside(i)) {
        return;
    }
    let ex = vec2<i32>(1, 0);
    let ez = vec2<i32>(0, 1);
    let near = water_near(i);
    let w = near.water;
    var slope = vec2<f32>(0.0);
    var foam = 0.0;
    if (w.y > -0.95) {
        // One-sided at the border, where the missing neighbor answers this cell's own level.
        let span = vec2<f32>(
            f32(i32(inside(i - ex)) + i32(inside(i + ex))),
            f32(i32(inside(i - ez)) + i32(inside(i + ez))),
        );
        let rise = vec2<f32>(
            surface_or(i + ex, w.x) - surface_or(i - ex, w.x),
            surface_or(i + ez, w.x) - surface_or(i - ez, w.x),
        );
        slope = clamp(rise / (span * map.step.x), vec2<f32>(-MAX_SLOPE), vec2<f32>(MAX_SLOPE));

        // The foam rides the water: this cell shows what was upstream one map ago.
        let from_cell = vec2<f32>(i + map.grid.zw) - w.zw * map.step.y / map.step.x;
        foam = foam_before(from_cell) * map.step.z;

        // Fast shallow water breaks at a jump (Froude number near 1), and where flows run into each other.
        let depth = max(w.y, 0.0);
        let speed = length(w.zw);
        let froude = speed / sqrt(GRAVITY * max(depth, 0.02));
        let rough = smoothstep(0.7, 1.3, froude) * smoothstep(0.3, 1.2, speed);
        let gather = -(cell_at(i + ex).z - cell_at(i - ex).z + cell_at(i + ez).w - cell_at(i - ez).w)
            / (2.0 * map.step.x);
        let front = smoothstep(0.4, 2.0, gather) * smoothstep(0.2, 0.8, speed);
        let made = min(rough + front, 1.0) * smoothstep(0.01, 0.05, depth);
        foam = min(foam + made * map.step.w * map.step.y, 1.2);
    }
    textureStore(surface_out, i, w);
    var bank_or_load = near.away;
    if (map.sediment.x > 0.0 && w.y > DRY) {
        let index = u32(i.y * map.grid.x + i.x);
        let load = deposits[index].x * map.sediment.y / max(cells[index].y, FILM);
        if (load > 0.0) {
            bank_or_load = -min(load, 4.0);
        }
    }
    textureStore(detail_out, i, vec4<f32>(slope, foam, bank_or_load));
}
