// SPDX-License-Identifier: MPL-2.0
// Spec 148 § 14. Each invocation gathers the same signed transfers that its neighbors send.
// The two sediment buffers follow the alternating water buffers, including on a window move.

struct SedimentParams {
    // cells per side, number of stirring discs (-1 on a move), shift in cells
    grid: vec4<i32>,
    // time / side, 1 / (2 * side), capacity coefficient, side
    step: vec4<f32>,
    // fractions picked up, settled and relaxed in this step, maximum visible relief
    rates: vec4<f32>,
    // center in meters from cell zero, radius, underside, then speed in the next row
    discs: array<vec4<f32>, 64>,
}

@group(0) @binding(0) var<uniform> params: SedimentParams;
@group(0) @binding(1) var<storage, read> water: array<vec4<f32>>;
// Suspended, net bed exchange, visible relief, signed balance discarded on scroll.
@group(0) @binding(2) var<storage, read> previous: array<vec4<f32>>;
@group(0) @binding(3) var<storage, read> mobility: array<f32>;
@group(0) @binding(4) var<storage, read_write> result: array<vec4<f32>>;

const DRY: f32 = 0.0001;

fn inside(p: vec2<i32>) -> bool {
    return all(p >= vec2<i32>(0)) && all(p < vec2<i32>(params.grid.x));
}

fn index_of(p: vec2<i32>) -> u32 {
    return u32(p.y * params.grid.x + p.x);
}

fn move_sediment(p: vec2<i32>, i: u32) {
    var lost = previous[i].w;
    if (!inside(p - params.grid.zw)) {
        lost += previous[i].x + previous[i].y;
    }
    let source_cell = p + params.grid.zw;
    var state = vec3<f32>(0.0);
    if (inside(source_cell)) {
        state = previous[index_of(source_cell)].xyz;
    }
    result[i] = vec4<f32>(state, lost);
}

fn transfer(i: u32) -> vec2<f32> {
    let cell = water[i];
    if (cell.y <= DRY) {
        return vec2<f32>(0.0);
    }
    let scale = previous[i].x * min(params.step.x, 0.9 / max(abs(cell.z) + abs(cell.w), 1.0e-8));
    return cell.zw * scale;
}

fn stirring(p: vec2<i32>, level: f32) -> f32 {
    var speed = 0.0;
    for (var j = 0; j < params.grid.y; j += 1) {
        let disc = params.discs[2 * j];
        let d = (vec2<f32>(p) * params.step.w - disc.xy) / disc.z;
        if (level > disc.w) {
            speed = max(speed, params.discs[2 * j + 1].x * (1.0 - d.x * d.x - d.y * d.y));
        }
    }
    return speed;
}

@compute @workgroup_size(8, 8, 1)
fn sediment(@builtin(global_invocation_id) id: vec3<u32>) {
    let p = vec2<i32>(id.xy);
    if (!inside(p)) {
        return;
    }
    let i = index_of(p);
    if (params.grid.y < 0) {
        move_sediment(p, i);
        return;
    }
    let n = params.grid.x;
    let l = index_of(vec2<i32>(max(0, p.x - 1), p.y));
    let r = index_of(vec2<i32>(min(n - 1, p.x + 1), p.y));
    let t = index_of(vec2<i32>(p.x, max(0, p.y - 1)));
    let b = index_of(vec2<i32>(p.x, min(n - 1, p.y + 1)));
    let q = transfer(i);
    let old = previous[i];
    var carried = old.x;
    if (l != i) {
        carried += max(transfer(l).x, 0.0) + min(q.x, 0.0);
    }
    if (r != i) {
        carried -= min(transfer(r).x, 0.0) + max(q.x, 0.0);
    }
    if (t != i) {
        carried += max(transfer(t).y, 0.0) + min(q.y, 0.0);
    }
    if (b != i) {
        carried -= min(transfer(b).y, 0.0) + max(q.y, 0.0);
    }
    let cell = water[i];
    let speed = length(cell.zw);
    let drop = vec2<f32>(water[l].x - water[r].x, water[t].x - water[b].x);
    let slope = dot(drop, cell.zw) * params.step.y / max(speed, 1.0e-6);
    let tilt = max(slope / sqrt(1.0 + slope * slope) + 0.12, 0.0);
    let drive = max(speed - 0.04, 0.0) * tilt + 0.3 * stirring(p, cell.x + cell.y);
    let capacity = min(params.step.z * drive * clamp(cell.y / 0.25, 0.0, 1.0), 0.1 * max(cell.y, 0.0));
    var change = (capacity - carried) * params.rates.y;
    if (cell.y <= DRY) {
        change = -carried;
    } else if (capacity > carried) {
        let pickup = (capacity - carried) * params.rates.x * mobility[i];
        change = min(pickup, max(params.rates.w + old.z, 0.0));
    }
    let relief = old.z * (1.0 - params.rates.z) - change;
    result[i] = vec4<f32>(carried + change, old.y - change, clamp(relief, -params.rates.w, params.rates.w), old.w);
}
