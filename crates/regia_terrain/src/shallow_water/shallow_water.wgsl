// SPDX-License-Identifier: MPL-2.0
// Shallow-water step (spec 148 § 3, ADR-16945). The same operations in the same order as `cpu.rs`; a change here
// belongs there too.

struct ShallowParams {
    // Cells per side, window shift in cells on X and Z (rebase), number of sources.
    grid: vec4<i32>,
    // Measure the deepest cell in this step; a rest level is set.
    flags: vec4<u32>,
    // Step (s), cell side (m), g n², deepest water whose waves the step can carry (m).
    timing: vec4<f32>,
    // Fastest flow (m/s), rest level above the datum (m), driest face that flows (m), flux weight.
    limits: vec4<f32>,
    // Gravity (m/s²), slope weight of an open border.
    physics: vec4<f32>,
    // -X, +X, -Z, +Z: 0 closed, 1 open, 2 level.
    border_kind: vec4<u32>,
    // Water level outside each side, above the datum (m).
    border_level: vec4<f32>,
    // Center from the first cell's center (m), radius (negative: everywhere), signed rate (m/s).
    sources: array<vec4<f32>, 16>,
}

struct ShallowCounters {
    // Bits of the largest depth. Depths are never negative, so their bits sort like their values.
    max_depth: atomic<u32>,
    limited_faces: atomic<u32>,
    // Depth changes summed over the cells: sources, borders, sea, seepage, window moves. Each is a signed 64-bit
    // number in units of 2^-28 m, low word first.
    ledger: array<atomic<u32>, 10>,
}

// What the window exchanges with the world (spec 148 § 12). Heights are above the window's datum.
struct ShallowCoupling {
    // Sea on, seepage on, number of discs, a water table exists.
    modes: vec4<u32>,
    // Sea may stand at -X, +X, -Z, +Z.
    sea_sides: vec4<u32>,
    // Still level, frame / seep path (s/m), strip width (cells), frame (s).
    still: vec4<f32>,
    // Share of the body's velocity taken on per substep; 1 when this frame fills the ground below the sea.
    disc: vec4<f32>,
    // First cell on X and Z and the end of the rectangle whose ground is refreshed.
    refresh: vec4<i32>,
    // Share of the sea's depth that a cell takes on this frame, by distance from the border.
    weights: array<vec4<f32>, 8>,
    // Height, velocity on X and Z, and presence of the sea, by side, row and point.
    samples: array<vec4<f32>, 520>,
    // By disc: center from the first cell's center, radius, underside; then velocity.
    discs: array<vec4<f32>, 32>,
}

const SEA_SAMPLES: i32 = 65;
const SEEP_PATH: f32 = 0.25;
const LEDGER_SOURCES: u32 = 0u;
const LEDGER_BORDERS: u32 = 1u;
const LEDGER_SEA: u32 = 2u;
const LEDGER_SOAK: u32 = 3u;
const LEDGER_MOVED: u32 = 4u;

@group(0) @binding(0) var<uniform> params: ShallowParams;
// Ground, depth, u, v.
@group(0) @binding(1) var<storage, read> cells: array<vec4<f32>>;
// Outflow to -X, +X, -Z, +Z. A slot on the window's border is signed: negative is inflow.
@group(0) @binding(2) var<storage, read> flux: array<vec4<f32>>;
@group(0) @binding(3) var<storage, read_write> result: array<vec4<f32>>;
@group(0) @binding(4) var<storage, read_write> counters: ShallowCounters;
// Height above the datum, seepage (m/s).
@group(0) @binding(5) var<storage, read> ground: array<vec2<f32>>;
@group(0) @binding(6) var<uniform> coupling: ShallowCoupling;

// Adds a depth change to the ledger. The two words of the sum carry into each other.
fn record(slot: u32, change: f32) {
    if change == 0.0 {
        return;
    }
    let size = abs(change);
    var high = u32(floor(size / 16.0));
    var low = u32((size - f32(high) * 16.0) * 268435456.0);
    if change < 0.0 {
        low = ~low + 1u;
        high = ~high + select(0u, 1u, low == 0u);
    }
    let before = atomicAdd(&counters.ledger[2u * slot], low);
    let carry = select(0u, 1u, before + low < low);
    atomicAdd(&counters.ledger[2u * slot + 1u], high + carry);
}

fn index_of(x: i32, z: i32) -> u32 {
    return u32(z * params.grid.x + x);
}

// Net flow through the face on the +X side of a cell. x = -1 is the window's low border.
fn net_x(x: i32, z: i32) -> f32 {
    if x < 0 {
        return -flux[index_of(0, z)].x;
    }
    if x == params.grid.x - 1 {
        return flux[index_of(x, z)].y;
    }
    return flux[index_of(x, z)].y - flux[index_of(x + 1, z)].x;
}

fn net_z(x: i32, z: i32) -> f32 {
    if z < 0 {
        return -flux[index_of(x, 0)].z;
    }
    if z == params.grid.x - 1 {
        return flux[index_of(x, z)].w;
    }
    return flux[index_of(x, z)].w - flux[index_of(x, z + 1)].z;
}

// Semi-implicit Manning friction on a flow over water of depth h.
fn friction(q: f32, h: f32) -> f32 {
    let speed = abs(q) / h;
    return q / (1.0 + params.timing.x * params.timing.z * speed / (h * pow(h, 1.0 / 3.0)));
}

// The sea beside the cell `along` a side, `ring` cells in from it.
fn sea_at(side: i32, along: i32, ring: i32) -> vec4<f32> {
    let t = (f32(along) + 0.5) / f32(params.grid.x) * f32(SEA_SAMPLES - 1);
    let i = min(i32(floor(t)), SEA_SAMPLES - 2);
    let f = t - f32(i);
    let across = min(f32(ring) / coupling.still.z, 1.0);
    let outer = 2 * side * SEA_SAMPLES + i;
    let inner = outer + SEA_SAMPLES;
    let a = coupling.samples[outer] + (coupling.samples[outer + 1] - coupling.samples[outer]) * f;
    let b = coupling.samples[inner] + (coupling.samples[inner + 1] - coupling.samples[inner]) * f;
    return a + (b - a) * across;
}

// Lane `i` (0..3) of a vector via select, avoiding dynamic vector indexing on mobile GPUs.
fn lane(v: vec4<f32>, i: i32) -> f32 {
    return select(select(v.w, v.z, i == 2), select(v.y, v.x, i == 0), i < 2);
}

fn lane_i32(v: vec4<i32>, i: i32) -> i32 {
    return select(select(v.w, v.z, i == 2), select(v.y, v.x, i == 0), i < 2);
}

fn lane_u32(v: vec4<u32>, i: i32) -> u32 {
    return select(select(v.w, v.z, i == 2), select(v.y, v.x, i == 0), i < 2);
}

// Whether the sea stands over a border cell with this ground.
fn meets_sea(side: i32, sea: vec4<f32>, height: f32) -> bool {
    return coupling.modes.x != 0u && lane_u32(coupling.sea_sides, side) != 0u && sea.w > 0.999 && height < sea.x;
}

// Outward flow between a border cell and a sea with this level and outward velocity (Flather 1976).
fn sea_flow(edge: vec4<f32>, level: f32, outward: f32) -> f32 {
    let outside = max(level - edge.x, 0.0);
    let h = max(edge.y, outside);
    if h <= params.limits.z {
        return 0.0;
    }
    let limit = h * params.limits.x;
    let q = outward * h + sqrt(params.physics.x * min(h, params.timing.w)) * (edge.y - outside);
    return clamp(q, -limit, limit);
}

// Flow through a face along `axis` after the bodies pushed it. `at` is the face's position from the first cell's
// center, `surface` the higher water surface beside it and `h` the depth of the face.
fn push_flow(flow: f32, axis: i32, at: vec2<f32>, surface: f32, h: f32) -> f32 {
    var q = flow;
    for (var i = 0; i < i32(coupling.modes.z); i += 1) {
        let disc = coupling.discs[2 * i];
        let d = at - disc.xy;
        if d.x * d.x + d.y * d.y <= disc.z * disc.z && surface > disc.w {
            let velocity = coupling.discs[2 * i + 1];
            q += coupling.disc.x * (select(velocity.x, velocity.y, axis == 1) * h - q);
        }
    }
    return q;
}

// New flow from cell a to cell b (x) and whether the stability limit held it (y). `old` has the old flows of the
// previous, this and the next face on the axis.
fn face_flow(a: vec4<f32>, b: vec4<f32>, old: vec3<f32>, axis: i32, at: vec2<f32>) -> vec2<f32> {
    let rise = b.x - a.x;
    let h = max(a.y - max(rise, 0.0), b.y - max(-rise, 0.0));
    if h <= params.limits.z {
        return vec2<f32>(0.0, 0.0);
    }
    let head = (a.x - b.x) + (a.y - b.y);
    let blended = params.limits.w * old.y + (1.0 - params.limits.w) * 0.5 * (old.x + old.z);
    let pushed = blended + params.timing.x * params.physics.x * min(h, params.timing.w) * head / params.timing.y;
    let q = push_flow(friction(pushed, h), axis, at, max(a.x + a.y, b.x + b.y), h);
    let limit = h * params.limits.x;
    let held = select(0.0, 1.0, h > params.timing.w || abs(q) > limit);
    return vec2<f32>(clamp(q, -limit, limit), held);
}

// Outward flow through the window's border at `edge`, whose neighbor inside is `inner`.
fn border_flow(kind: u32, level: f32, edge: vec4<f32>, inner: vec4<f32>, own: f32, inside: f32) -> f32 {
    if kind == 0u {
        return 0.0;
    }
    let dt = params.timing.x;
    let g = params.physics.x;
    if kind == 1u {
        let h = edge.y;
        if h <= params.limits.z {
            return 0.0;
        }
        let depth = min(h, params.timing.w);
        let carried = own + min(sqrt(g * depth) * dt / params.timing.y, 1.0) * (inside - own);
        let head = (inner.x - edge.x) + (inner.y - edge.y);
        let driven = friction(own + dt * g * depth * head / params.timing.y, h);
        let q = (1.0 - params.physics.y) * carried + params.physics.y * driven;
        return clamp(q, 0.0, h * params.limits.x);
    }
    let outside = max(level - edge.x, 0.0);
    let h = max(edge.y, outside);
    if h <= params.limits.z {
        return 0.0;
    }
    let limit = h * params.limits.x;
    return clamp(sqrt(g * min(h, params.timing.w)) * (edge.y - outside), -limit, limit);
}

@compute @workgroup_size(8, 8, 1)
fn step_flux(@builtin(global_invocation_id) id: vec3<u32>) {
    let x = i32(id.x);
    let z = i32(id.y);
    let last = params.grid.x - 1;
    if x > last || z > last {
        return;
    }
    let own = cells[index_of(x, z)];
    var out_low_x = 0.0;
    var out_high_x = 0.0;
    var out_low_z = 0.0;
    var out_high_z = 0.0;
    var held = 0.0;
    let side = params.timing.y;
    let at = vec2<f32>(f32(x) * side, f32(z) * side);

    let low_x = net_x(x - 1, z);
    let high_x = net_x(x, z);
    if x == 0 {
        let sea = sea_at(0, z, 0);
        if meets_sea(0, sea, own.x) {
            out_low_x = sea_flow(own, sea.x, -sea.y);
        } else {
            out_low_x = border_flow(params.border_kind.x, params.border_level.x, own, cells[index_of(1, z)], -low_x, -high_x);
        }
    } else {
        let face = face_flow(cells[index_of(x - 1, z)], own, vec3<f32>(net_x(x - 2, z), low_x, high_x), 0, vec2<f32>((f32(x) - 0.5) * side, at.y));
        out_low_x = max(-face.x, 0.0);
        held += face.y;
    }
    if x == last {
        let sea = sea_at(1, z, 0);
        if meets_sea(1, sea, own.x) {
            out_high_x = sea_flow(own, sea.x, sea.y);
        } else {
            out_high_x = border_flow(params.border_kind.y, params.border_level.y, own, cells[index_of(x - 1, z)], high_x, low_x);
        }
    } else {
        let face = face_flow(own, cells[index_of(x + 1, z)], vec3<f32>(low_x, high_x, net_x(x + 1, z)), 0, vec2<f32>((f32(x) + 0.5) * side, at.y));
        out_high_x = max(face.x, 0.0);
        held += face.y;
    }

    let low_z = net_z(x, z - 1);
    let high_z = net_z(x, z);
    if z == 0 {
        let sea = sea_at(2, x, 0);
        if meets_sea(2, sea, own.x) {
            out_low_z = sea_flow(own, sea.x, -sea.z);
        } else {
            out_low_z = border_flow(params.border_kind.z, params.border_level.z, own, cells[index_of(x, 1)], -low_z, -high_z);
        }
    } else {
        let face = face_flow(cells[index_of(x, z - 1)], own, vec3<f32>(net_z(x, z - 2), low_z, high_z), 1, vec2<f32>(at.x, (f32(z) - 0.5) * side));
        out_low_z = max(-face.x, 0.0);
        held += face.y;
    }
    if z == last {
        let sea = sea_at(3, x, 0);
        if meets_sea(3, sea, own.x) {
            out_high_z = sea_flow(own, sea.x, sea.z);
        } else {
            out_high_z = border_flow(params.border_kind.w, params.border_level.w, own, cells[index_of(x, z - 1)], high_z, low_z);
        }
    } else {
        let face = face_flow(own, cells[index_of(x, z + 1)], vec3<f32>(low_z, high_z, net_z(x, z + 1)), 1, vec2<f32>(at.x, (f32(z) + 0.5) * side));
        out_high_z = max(face.x, 0.0);
        held += face.y;
    }

    // A cell never gives more than it holds. Inflow slots keep their value.
    let leaving = (max(out_low_x, 0.0) + max(out_high_x, 0.0)) + (max(out_low_z, 0.0) + max(out_high_z, 0.0));
    let wanted = leaving * params.timing.x;
    let stored = own.y * params.timing.y;
    var share = 1.0;
    if wanted > stored {
        share = stored / wanted;
    }
    let slots = vec4<f32>(out_low_x, out_high_x, out_low_z, out_high_z);
    result[index_of(x, z)] = select(slots, slots * share, slots > vec4<f32>(0.0));
    if held > 0.0 {
        atomicAdd(&counters.limited_faces, u32(held));
    }
}

@compute @workgroup_size(8, 8, 1)
fn step_depth(@builtin(global_invocation_id) id: vec3<u32>) {
    let x = i32(id.x);
    let z = i32(id.y);
    if x >= params.grid.x || z >= params.grid.x {
        return;
    }
    let dt = params.timing.x;
    let side = params.timing.y;
    let low_x = net_x(x - 1, z);
    let high_x = net_x(x, z);
    let low_z = net_z(x, z - 1);
    let high_z = net_z(x, z);
    let at = vec2<f32>(f32(x) * side, f32(z) * side);
    var rate = 0.0;
    for (var i = 0; i < params.grid.w; i += 1) {
        let source = params.sources[i];
        let d = at - source.xy;
        if source.z < 0.0 || d.x * d.x + d.y * d.y <= source.z * source.z {
            rate += source.w;
        }
    }
    let cell = cells[index_of(x, z)];
    let gain = ((low_x - high_x) + (low_z - high_z)) / side;
    let depth = max(cell.y + dt * gain + dt * rate, 0.0);
    if rate != 0.0 {
        record(LEDGER_SOURCES, depth - (cell.y + dt * gain));
    }
    let last = params.grid.x - 1;
    if x == 0 || z == 0 || x == last || z == last {
        var inflow = 0.0;
        inflow += select(0.0, low_x, x == 0);
        inflow += select(0.0, -high_x, x == last);
        inflow += select(0.0, low_z, z == 0);
        inflow += select(0.0, -high_z, z == last);
        record(LEDGER_BORDERS, dt * inflow / side);
    }
    let mean = 0.5 * (cell.y + depth);
    var velocity = vec2<f32>(0.0, 0.0);
    if mean > params.limits.z {
        let flow = vec2<f32>(0.5 * (low_x + high_x), 0.5 * (low_z + high_z));
        velocity = clamp(flow / mean, vec2<f32>(-params.limits.x), vec2<f32>(params.limits.x));
    }
    result[index_of(x, z)] = vec4<f32>(cell.x, depth, velocity.x, velocity.y);
    if params.flags.x != 0u {
        atomicMax(&counters.max_depth, bitcast<u32>(depth));
    }
}

// Cell index before the window moved, or -1 for a cell that enters.
fn index_before(x: i32, z: i32) -> i32 {
    let old_x = x + params.grid.y;
    let old_z = z + params.grid.z;
    if old_x < 0 || old_z < 0 || old_x >= params.grid.x || old_z >= params.grid.x {
        return -1;
    }
    return old_z * params.grid.x + old_x;
}

@compute @workgroup_size(8, 8, 1)
fn rebase_cells(@builtin(global_invocation_id) id: vec3<u32>) {
    let x = i32(id.x);
    let z = i32(id.y);
    if x >= params.grid.x || z >= params.grid.x {
        return;
    }
    let at = index_of(x, z);
    // The cell with this index left the window when its new place is outside.
    let new_x = x - params.grid.y;
    let new_z = z - params.grid.z;
    if new_x < 0 || new_z < 0 || new_x >= params.grid.x || new_z >= params.grid.x {
        record(LEDGER_MOVED, -cells[at].y);
    }
    let height = ground[at].x;
    let before = index_before(x, z);
    if before >= 0 {
        result[at] = vec4<f32>(height, cells[u32(before)].yzw);
    } else {
        var depth = 0.0;
        if params.flags.y != 0u {
            depth = max(params.limits.y - height, 0.0);
        }
        record(LEDGER_MOVED, depth);
        result[at] = vec4<f32>(height, depth, 0.0, 0.0);
    }
}

@compute @workgroup_size(8, 8, 1)
fn rebase_flux(@builtin(global_invocation_id) id: vec3<u32>) {
    let x = i32(id.x);
    let z = i32(id.y);
    if x >= params.grid.x || z >= params.grid.x {
        return;
    }
    let before = index_before(x, z);
    if before >= 0 {
        result[index_of(x, z)] = flux[u32(before)];
    } else {
        result[index_of(x, z)] = vec4<f32>(0.0);
    }
}

// Seepage and the sea's strip, once a frame. `result` is the current cells.
@compute @workgroup_size(8, 8, 1)
fn couple(@builtin(global_invocation_id) id: vec3<u32>) {
    let x = i32(id.x);
    let z = i32(id.y);
    let size = params.grid.x;
    if x >= size || z >= size {
        return;
    }
    let at = index_of(x, z);
    let cell = result[at];
    let soak = ground[at].y;

    var seeped = cell.y;
    if coupling.modes.y != 0u && soak > 0.0 {
        var pull = -SEEP_PATH;
        if coupling.modes.w != 0u {
            pull = clamp(coupling.still.x - (cell.x + cell.y), -SEEP_PATH, SEEP_PATH);
        }
        seeped = max(cell.y + soak * coupling.still.y * pull, 0.0);
    }

    var depth = seeped;
    if coupling.modes.x != 0u {
        if coupling.disc.y != 0.0 {
            depth = max(depth, coupling.still.x - cell.x);
        }
        var side = 4;
        var ring = i32(coupling.still.z);
        let rings = vec4<i32>(x, size - 1 - x, z, size - 1 - z);
        for (var i = 0; i < 4; i += 1) {
            let distance = lane_i32(rings, i);
            if lane_u32(coupling.sea_sides, i) != 0u && distance < ring {
                side = i;
                ring = distance;
            }
        }
        if side < 4 {
            let sea = sea_at(side, select(x, z, side < 2), ring);
            if meets_sea(side, sea, cell.x) {
                let share = lane(coupling.weights[ring / 4], ring % 4);
                depth += share * ((sea.x - cell.x) - depth);
            }
        }
    }
    record(LEDGER_SOAK, seeped - cell.y);
    record(LEDGER_SEA, depth - seeped);
    result[at] = vec4<f32>(cell.x, depth, cell.z, cell.w);
}

// New ground under the cells of a rectangle. `result` is the current cells; the water keeps its depth.
@compute @workgroup_size(8, 8, 1)
fn refresh_ground(@builtin(global_invocation_id) id: vec3<u32>) {
    let x = coupling.refresh.x + i32(id.x);
    let z = coupling.refresh.y + i32(id.y);
    if x >= coupling.refresh.z || z >= coupling.refresh.w {
        return;
    }
    let at = index_of(x, z);
    result[at].x = ground[at].x;
}
