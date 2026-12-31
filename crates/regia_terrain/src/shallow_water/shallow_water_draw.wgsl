// SPDX-License-Identifier: MPL-2.0
// Draws the shallow-water window with the water bodies' own shading (spec 148 § 13). This text is appended to
// `water_body.wgsl`, whose fragment entries become the functions `shade_water` and `publish_water`
// (`draw.rs`, `flowing_source`): there is no second water material.
//
// `fs_shallow` shades the window's surface, `fs_shallow_bank` the wet ground beside it. `fs_shared` shades every
// other body and gives way to the window, so that the two drawn over each other cover the ground exactly as much as
// one of them alone.

struct ShallowDraw {
    // world X and Z of the first cell's center, cell side (m), cells per side
    grid: vec4<f32>,
    // datum (m), width of the hand-over strip (m), debug view (6 depth, 7 velocity, 8 owner; 0 off),
    // seconds between the two maps
    view: vec4<f32>,
    // flow of the body beside the window along X and Z (m/s), its still level (m), 0
    body: vec4<f32>,
    // slot of that body, bit per body slot that gives way to the window, 0, 0
    slots: vec4<u32>,
    // the last map: world X and Z of its first cell's center, 0, 0
    before: vec4<f32>,
    // clip space of the last frame
    before_view_proj: mat4x4<f32>,
    silt_absorb: vec4<f32>,
    silt_scatter: vec4<f32>,
}

@group(3) @binding(0) var<uniform> shallow: ShallowDraw;
@group(3) @binding(1) var shallow_surface: texture_2d<f32>;
@group(3) @binding(2) var shallow_detail: texture_2d<f32>;
@group(3) @binding(3) var shallow_surface_before: texture_2d<f32>;

// What the flowing water adds to the shared shading.
struct SurfaceCarry {
    // slope of the flowing surface along X and Z
    grad: vec2<f32>,
    // foam density it carries
    foam: f32,
    // share of the sea's own waves and foam that stays
    sea: f32,
    // 1 = the surface being shaded is the window's
    on: f32,
    // Optical load of the suspended grains in the shaded column.
    suspended: f32,
}

const CHUNK_CELLS: i32 = 16;
const NO_WATER_NEAR: f32 = -0.95;
// Water thinner than this fades out (m).
const EDGE_DEPTH: f32 = 0.004;
// Depth over which the wet ground gives way to the look of the water over it (m).
const FILM_DEPTH: f32 = 0.01;
// Dry cells carry a level up to this many cells from the water (`REACH` of `shallow_map.wgsl`).
const LEVEL_REACH: f32 = 3.0;

// How far world (x, z) lies inside the ring of outermost cell centers, in widths of the strip; below 0 outside.
fn shallow_ring(p: vec2<f32>) -> f32 {
    let lo = p - shallow.grid.xy;
    let hi = shallow.grid.xy + vec2<f32>((shallow.grid.w - 1.0) * shallow.grid.z) - p;
    return min(min(lo.x, lo.y), min(hi.x, hi.y)) / shallow.view.y;
}

// Cover of the window's surface: the outer quarter of the strip hands the picture over.
fn shallow_share(ring: f32) -> f32 {
    return smoothstep(0.0, 0.25, ring);
}

// Share of the sea in the shape of the window's surface. It is 1 while both surfaces are visible, so they are
// the same surface there; the rest of the strip bends it into the flowing water.
fn shallow_sea(ring: f32) -> f32 {
    return 1.0 - smoothstep(0.25, 1.0, ring);
}

// The swash strip is not drawn where the window is.
fn swash_beside_shallow(p: vec2<f32>) -> f32 {
    return 1.0 - shallow_share(shallow_ring(p));
}

struct ShallowTaps {
    at: vec2<i32>,
    f: vec2<f32>,
}

fn shallow_taps(p: vec2<f32>, first: vec2<f32>) -> ShallowTaps {
    let last = shallow.grid.w - 1.0;
    let g = clamp((p - first) / shallow.grid.z, vec2<f32>(0.0), vec2<f32>(last));
    let base = min(floor(g), vec2<f32>(last - 1.0));
    return ShallowTaps(vec2<i32>(base), g - base);
}

fn shallow_mix(a: vec4<f32>, b: vec4<f32>, c: vec4<f32>, d: vec4<f32>, f: vec2<f32>) -> vec4<f32> {
    return mix(mix(a, b, f.x), mix(c, d, f.x), f.y);
}

// Surface above the datum, signed depth and velocity at world (x, z).
fn shallow_water_at(p: vec2<f32>) -> vec4<f32> {
    let t = shallow_taps(p, shallow.grid.xy);
    return shallow_mix(
        textureLoad(shallow_surface, t.at, 0),
        textureLoad(shallow_surface, t.at + vec2<i32>(1, 0), 0),
        textureLoad(shallow_surface, t.at + vec2<i32>(0, 1), 0),
        textureLoad(shallow_surface, t.at + vec2<i32>(1, 1), 0),
        t.f,
    );
}

fn shallow_detail_at(p: vec2<f32>) -> vec4<f32> {
    let t = shallow_taps(p, shallow.grid.xy);
    return shallow_mix(
        textureLoad(shallow_detail, t.at, 0),
        textureLoad(shallow_detail, t.at + vec2<i32>(1, 0), 0),
        textureLoad(shallow_detail, t.at + vec2<i32>(0, 1), 0),
        textureLoad(shallow_detail, t.at + vec2<i32>(1, 1), 0),
        t.f,
    );
}

struct SeaPoint {
    // offset of the resting water from the ring grid's center
    rest: vec2<f32>,
    // world height of the sea without the world displacement
    height: f32,
    // rise of the waves over the still level, without the wakes
    rise: f32,
}

// The body beside the window at world (x, z). Its waves also move water sideways, so the resting point that ends
// up at (x, z) is found by two fixed-point steps.
fn sea_point(p: vec2<f32>) -> SeaPoint {
    let b = shallow.slots.x;
    let l0 = p - swell.grid.xy;
    if (swell.b[b].level.y < 0.5) {
        return SeaPoint(l0, shallow.body.z + wake_at(b, p).x, 0.0);
    }
    let bed = shore_at(shore_field(b), p, shore.flags.x > 0.5);
    let w = ocean_weight(b, bed.sample.x);
    // A lake's vertices stay where they are and keep every wave, as in `vs_main`.
    let lake = swell.b[b].level.y > 1.5;
    let cell = select(ring_cell(l0), 0.0, lake);
    var l = l0;
    var d = vec3<f32>(0.0);
    for (var k = 0; k < 3; k = k + 1) {
        l = l0 - select(d.xz, vec2<f32>(0.0), lake);
        d = vec3<f32>(0.0);
        if (w < 1.0) {
            d = (1.0 - w) * swell_at(b, l, cell, bed).offset;
        }
        if (w > 0.0) {
            d = d + w * ocean_offset(l, cell);
        }
    }
    return SeaPoint(l, swell.b[b].level.x + d.y + wake_at(b, p).x, d.y);
}

struct ShallowPoint {
    world: vec3<f32>,
    rest: vec2<f32>,
    // where this water was one map ago
    before: vec3<f32>,
    // share of the sea's waves in the height (`VsOut.rise`)
    rise: f32,
}

// Level of the map at a cell. Coarse meshes step over the dry cells that carry a level, so they look one step
// further for it.
fn shallow_level(cell: vec2<i32>, stride: i32) -> f32 {
    let own = textureLoad(shallow_surface, cell, 0);
    if (own.y > NO_WATER_NEAR || stride <= 1) {
        return own.x;
    }
    let last = i32(shallow.grid.w) - 1;
    var sum = vec2<f32>(0.0);
    for (var z = -1; z <= 1; z = z + 1) {
        for (var x = -1; x <= 1; x = x + 1) {
            let at = cell + vec2<i32>(x, z) * stride;
            if (any(at < vec2<i32>(0)) || any(at > vec2<i32>(last))) {
                continue;
            }
            let n = textureLoad(shallow_surface, at, 0);
            if (n.y > NO_WATER_NEAR) {
                sum = sum + vec2<f32>(n.x, 1.0);
            }
        }
    }
    if (sum.y < 0.5) {
        return own.x;
    }
    // Never above this ground by more than a film: `own` is one meter below it.
    return min(sum.x / sum.y, own.x + 1.0);
}

fn shallow_point(cell: vec2<i32>, stride: i32) -> ShallowPoint {
    let p = shallow.grid.xy + vec2<f32>(cell) * shallow.grid.z;
    let sea = shallow_sea(shallow_ring(p));
    let water = textureLoad(shallow_surface, cell, 0);
    let lift = world_lift(p);
    let l0 = p - swell.grid.xy;
    let flowing = shallow.view.x + shallow_level(cell, stride);
    var height = flowing;
    var rest = l0;
    var rise = 0.0;
    if (sea > 0.0) {
        let beside = sea_point(p);
        height = mix(flowing, beside.height, sea);
        rest = mix(l0, beside.rest, sea);
        rise = beside.rise * sea;
    }
    // The last map, upstream. The sea's own waves are taken as standing still over one frame.
    let from_xz = p - water.zw * shallow.view.w * (1.0 - sea);
    let t = shallow_taps(from_xz, shallow.before.xy);
    let old = shallow_mix(
        textureLoad(shallow_surface_before, t.at, 0),
        textureLoad(shallow_surface_before, t.at + vec2<i32>(1, 0), 0),
        textureLoad(shallow_surface_before, t.at + vec2<i32>(0, 1), 0),
        textureLoad(shallow_surface_before, t.at + vec2<i32>(1, 1), 0),
        t.f,
    );
    let known = old.y > NO_WATER_NEAR && water.y > NO_WATER_NEAR;
    let old_height = mix(select(flowing, shallow.view.x + old.x, known), height, sea);
    return ShallowPoint(
        vec3<f32>(p.x, height + lift, p.y),
        rest,
        vec3<f32>(from_xz.x, old_height + lift, from_xz.y),
        rise,
    );
}

struct ShallowOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) world: vec3<f32>,
    @location(1) rest: vec2<f32>,
    @location(2) before: vec3<f32>,
    @location(3) rise: f32,
}

fn shallow_out(p: ShallowPoint) -> ShallowOut {
    return ShallowOut(frame.view_proj * vec4<f32>(p.world, 1.0), p.world, p.rest, p.before, p.rise);
}

// `chunk`: chunk along X and Z, cells per quad side, then two bits per edge (-X, +X, -Z, +Z) with the exponent of
// the coarser neighbor's quad side.
@vertex
fn vs_shallow(@builtin(vertex_index) i: u32, @location(0) chunk: vec4<u32>) -> ShallowOut {
    let stride = i32(chunk.z);
    let per = CHUNK_CELLS / stride;
    let quad = i32(i / 6u);
    let k = i % 6u;
    // Two triangles: (0,0) (0,1) (1,0) and (1,0) (0,1) (1,1).
    let corner = vec2<i32>(i32(k == 2u || k == 3u || k == 5u), i32(k == 1u || k == 4u || k == 5u));
    let local = (vec2<i32>(quad % per, quad / per) + corner) * stride;
    let first = vec2<i32>(chunk.xy) * CHUNK_CELLS;
    let last = vec2<i32>(i32(shallow.grid.w) - 1);
    let cell = min(first + local, last);

    // On an edge toward a coarser chunk the vertex lies on that chunk's straight side.
    var coarse = stride;
    var along = vec2<i32>(0);
    if (local.x == 0 || local.x == CHUNK_CELLS) {
        coarse = i32(1u << ((chunk.w >> select(0u, 2u, local.x != 0)) & 3u));
        along = vec2<i32>(0, 1);
    }
    if (local.y == 0 || local.y == CHUNK_CELLS) {
        let side = i32(1u << ((chunk.w >> select(4u, 6u, local.y != 0)) & 3u));
        // A corner is a vertex of every neighbor: no change there.
        coarse = select(side, stride, along.y == 1);
        along = vec2<i32>(1, 0);
    }
    let step_along = local.x * along.x + local.y * along.y;
    let over = step_along % coarse;
    if (coarse <= stride || over == 0) {
        return shallow_out(shallow_point(cell, max(coarse, stride)));
    }
    let low = min(first + local - along * over, last);
    let high = min(low + along * coarse, last);
    let span = (high.x - low.x) + (high.y - low.y);
    let part = (cell.x - low.x) + (cell.y - low.y);
    if (span <= 0) {
        return shallow_out(shallow_point(low, coarse));
    }
    let t = f32(part) / f32(span);
    let a = shallow_point(low, coarse);
    let b = shallow_point(high, coarse);
    return shallow_out(ShallowPoint(
        mix(a.world, b.world, t),
        mix(a.rest, b.rest, t),
        mix(a.before, b.before, t),
        mix(a.rise, b.rise, t),
    ));
}

struct ShallowCover {
    // cover of the window's surface
    share: f32,
    // the scene lies in front of the surface
    front: bool,
}

// Who owns this pixel: the ground point where the scene is in front of the surface, else the surface point.
fn shallow_cover(clip: vec4<f32>, surface: vec2<f32>) -> ShallowCover {
    let d_scene = textureLoad(depth_tex, vec2<i32>(clip.xy), 0);
    let front = d_scene < 1.0 && linear_depth(d_scene) < linear_depth(clip.z) - 0.005;
    let ground = world_at(clip.xy * frame.screen.zw, d_scene);
    return ShallowCover(shallow_share(shallow_ring(select(surface, ground.xz, front))), front);
}

// Cover at the waterline: 0 on dry ground, 1 from a film of `EDGE_DEPTH`. The shared shading has its own soft
// shoreline by depth, so this only hides the first moment of a cell that gets wet.
fn shallow_edge(depth: f32, sea: f32) -> f32 {
    return smoothstep(0.0, EDGE_DEPTH, mix(depth, 1.0, sea));
}

struct ShallowBank {
    // level of the water beside this ground, above the datum (m)
    level: f32,
    // share of the wet band that stays: 0 where no water is near
    near: f32,
}

// The water beside dry ground at world (x, z). Cells farther than `LEVEL_REACH` from the water have no level and
// do not count. The band ends there, by its distance from the waterline, so its border moves with the waterline and
// not with the cells that get wet.
fn shallow_bank(p: vec2<f32>) -> ShallowBank {
    let t = shallow_taps(p, shallow.grid.xy);
    let a = textureLoad(shallow_surface, t.at, 0);
    let b = textureLoad(shallow_surface, t.at + vec2<i32>(1, 0), 0);
    let c = textureLoad(shallow_surface, t.at + vec2<i32>(0, 1), 0);
    let d = textureLoad(shallow_surface, t.at + vec2<i32>(1, 1), 0);
    let share = vec4<f32>((1.0 - t.f.x) * (1.0 - t.f.y), t.f.x * (1.0 - t.f.y), (1.0 - t.f.x) * t.f.y, t.f.x * t.f.y);
    let known = share * step(vec4<f32>(NO_WATER_NEAR), vec4<f32>(a.y, b.y, c.y, d.y));
    let total = dot(known, vec4<f32>(1.0));
    if (total <= 1.0e-4) {
        return ShallowBank(shallow.body.z - shallow.view.x, 0.0);
    }
    let levels = vec4<f32>(a.x, b.x, c.x, d.x);
    let away = max(0.0, shallow_detail_at(p).w) / LEVEL_REACH;
    return ShallowBank(dot(known, levels) / total, 1.0 - smoothstep(0.7, 1.0, away));
}

// The window is a level body: the side of its triangles says nothing about the eye (`eye_beneath`), so its entries
// pass `false` for the front face, and its grade is 0.
fn shallow_vs_out(in: ShallowOut, flow: vec2<f32>) -> VsOut {
    let b = shallow.slots.x;
    let swell_on = swell.b[b].level.y > 0.5;
    let still = swell.grid.xy + in.rest;
    let from_xz = select(in.world.xz, still, swell_on);
    return VsOut(
        in.clip,
        in.world,
        b,
        flow,
        vec2<f32>(1.0, 0.0),
        0.0,
        PLANE_HALF_WIDTH * 10.0,
        vec2<f32>(-from_xz.y, from_xz.x),
        select(vec2<f32>(0.0), in.rest, swell_on),
        in.rise,
        0.0,
    );
}

// Water over the baked shore bed for the sea's shore foam. The window ends at its own waterline: a flooded hollow
// or a creek stands on ground that the shore field calls dry, so only the other bodies are cut there.
fn carried_shore_depth(carry: SurfaceCarry, f: i32, b: u32, bed: f32, in: VsOut, lift: f32) -> f32 {
    if (carry.on < 0.5) {
        return shore_depth(f, b, bed, in, lift);
    }
    return bed + select(lift, in.rise, shore.flags.x > 0.5 && swell.b[b].level.y > 0.5);
}

fn shallow_debug(water: vec4<f32>, ring: f32) -> vec3<f32> {
    let unit = frame.sky_horizon.g;
    if (shallow.view.z < 6.5) {
        // Depth: 0 black, 1 m half, deep white.
        let d = max(water.y, 0.0);
        return vec3<f32>(d / (d + 1.0)) * unit;
    }
    if (shallow.view.z < 7.5) {
        // Velocity along X (red) and Z (green) around one half at rest, speed in blue.
        let v = clamp(water.zw * 0.25 + vec2<f32>(0.5), vec2<f32>(0.0), vec2<f32>(1.0));
        return vec3<f32>(v, min(length(water.zw) * 0.25, 1.0)) * unit;
    }
    // Owner: the window green, blended toward the sea's blue across the strip.
    return mix(vec3<f32>(0.0, 1.0, 0.0), vec3<f32>(0.0, 0.0, 1.0), shallow_sea(ring)) * unit;
}

// One triangle over the whole picture.
@vertex
fn vs_shallow_bank(@builtin(vertex_index) i: u32) -> ShallowOut {
    let at = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    return ShallowOut(vec4<f32>(at * 2.0 - vec2<f32>(1.0), 1.0, 1.0), vec3<f32>(0.0), vec2<f32>(0.0), vec3<f32>(0.0), 0.0);
}

// The wet band on the ground beside the window's water. It follows from the ground in the pixel alone and is drawn
// once per pixel: the view ray can meet the window's mesh several times below the ground, and each time would darken
// the ground again.
@fragment
fn fs_shallow_bank(in: ShallowOut) -> @location(0) vec4<f32> {
    let d_scene = textureLoad(depth_tex, vec2<i32>(in.clip.xy), 0);
    let ground = world_at(in.clip.xy * frame.screen.zw, d_scene);
    let ring = shallow_ring(ground.xz);
    if (d_scene >= 1.0 || ring <= 0.0 || shallow.view.z > 5.5) {
        discard;
    }
    let sea = shallow_sea(ring);
    let bank = shallow_bank(ground.xz);
    var cover = shallow_share(ring) * mix(bank.near, 1.0, sea);
    if (cover <= 0.0) {
        discard;
    }
    var level = shallow.view.x + bank.level;
    var rest = ground.xz - swell.grid.xy;
    var rise = 0.0;
    if (sea > 0.0) {
        let beside = sea_point(ground.xz);
        level = mix(level, beside.height, sea);
        rest = mix(rest, beside.rest, sea);
        rise = beside.rise * sea;
    }
    level = level + world_lift(ground.xz);
    if (ground.y < level) {
        // Under water. The clear water over a thin film shows the ground as it is, so the ground stays wet there.
        cover = cover * (1.0 - smoothstep(0.0, FILM_DEPTH, mix(shallow_water_at(ground.xz).y, 1.0, sea)));
        if (cover <= 0.0) {
            discard;
        }
    }
    // The shared shading measures the band from the point where the view ray through this ground meets the level of
    // the water, as on a flat body.
    let eye = frame.eye.xyz;
    let along = max(eye.y - level, 0.0) / max(eye.y - ground.y, 1.0e-3);
    let beside_xz = eye.xz + (ground.xz - eye.xz) * along;
    let world = vec3<f32>(beside_xz.x, level, beside_xz.y);
    // Behind everything, so the shared shading takes the pixel for ground.
    let clip = vec4<f32>(in.clip.xy, 1.0, 1.0);
    let still = SurfaceCarry(vec2<f32>(0.0), 0.0, sea, 1.0, 0.0);
    return shade_water(shallow_vs_out(ShallowOut(clip, world, rest, world, rise), vec2<f32>(0.0)), false, still) * cover;
}

@fragment
fn fs_shallow(in: ShallowOut) -> @location(0) vec4<f32> {
    let p = in.world.xz;
    let water = shallow_water_at(p);
    let detail = shallow_detail_at(p);
    let ring = shallow_ring(p);
    let sea = shallow_sea(ring);
    let own = shallow_cover(in.clip, p);
    // The ground stands in front of the surface, or the surface has run out over dry ground: `fs_shallow_bank` has
    // drawn the wet band there.
    if (own.front || mix(water.y, 1.0, sea) <= 0.0) {
        discard;
    }
    let cover = own.share * shallow_edge(water.y, sea);
    if (cover <= 0.0) {
        discard;
    }
    let flow = mix(water.zw, shallow.body.xy, sea);
    var grad = detail.xy;
    if (frame.world_head.x > 0u) {
        grad = grad + world_field(p).yz;
    }
    let carry = SurfaceCarry(grad * (1.0 - sea), detail.z * (1.0 - sea), sea, 1.0, max(-detail.w, 0.0) * (1.0 - sea));
    let color = shade_water(shallow_vs_out(in, flow), false, carry);
    if (shallow.view.z > 5.5) {
        return finish(shallow_debug(water, ring), 1.0) * cover;
    }
    return color * cover;
}

// `true` when the body in `slot` is not drawn where the window is.
fn gives_way(slot: u32, half_width: f32) -> bool {
    return half_width >= PLANE_HALF_WIDTH && ((shallow.slots.y >> min(slot, 15u)) & 1u) == 1u;
}

@fragment
fn fs_shared(in: VsOut, @builtin(front_facing) front_face: bool) -> @location(0) vec4<f32> {
    let cut = gives_way(in.body, in.half_width);
    let share = select(0.0, shallow_cover(in.clip, in.world.xz).share, cut);
    if (share >= 1.0) {
        discard;
    }
    let color = shade_water(in, front_face, SurfaceCarry(vec2<f32>(0.0), 0.0, 1.0, 0.0, 0.0));
    if (shallow.view.z > 7.5) {
        return finish(vec3<f32>(0.0, 0.0, frame.sky_horizon.g), 1.0) * (1.0 - share);
    }
    // This body is drawn first and the window over it with cover `share`. With the same water in both, this
    // factor leaves exactly the light and the cover of one surface.
    return color * ((1.0 - share) / max(1.0 - color.a * share, 1.0e-4));
}

@fragment
fn fs_shallow_surface(in: ShallowOut) -> @location(0) vec4<f32> {
    let p = in.world.xz;
    let water = shallow_water_at(p);
    let ring = shallow_ring(p);
    if (shallow_share(ring) < 0.5 || mix(water.y, 1.0, shallow_sea(ring)) < 0.5 * EDGE_DEPTH) {
        discard;
    }
    return publish_water(shallow_vs_out(in, water.zw), false, shallow_load(p), true);
}

@fragment
fn fs_shared_surface(in: VsOut, @builtin(front_facing) front_face: bool) -> @location(0) vec4<f32> {
    if (gives_way(in.body, in.half_width) && shallow_share(shallow_ring(in.world.xz)) >= 0.5) {
        discard;
    }
    return publish_water(in, front_face, 0.0, false);
}

// Screen motion of the water: where it was on the last frame minus where it is, in uv.
@fragment
fn fs_shallow_motion(in: ShallowOut) -> @location(0) vec4<f32> {
    let p = in.world.xz;
    let ring = shallow_ring(p);
    let own = shallow_cover(in.clip, p);
    let edge = shallow_edge(shallow_water_at(p).y, shallow_sea(ring));
    let old = shallow.before_view_proj * vec4<f32>(in.before, 1.0);
    if (own.front || own.share * edge < 0.5 || old.w <= 1.0e-5) {
        discard;
    }
    let old_uv = vec2<f32>(0.5 * old.x / old.w + 0.5, 0.5 - 0.5 * old.y / old.w);
    return vec4<f32>(old_uv - in.clip.xy * frame.screen.zw, 0.0, 1.0);
}

// Dry banks store positive distance in the same channel. Fade the load out before the sea takes over.
fn shallow_load(p: vec2<f32>) -> f32 {
    let sea = shallow_sea(shallow_ring(p));
    if (sea >= 1.0) {
        return 0.0;
    }
    return max(-shallow_detail_at(p).w, 0.0) * (1.0 - sea);
}

// Piecewise constant columns along the eye ray. The window can affect a short stretch
// of a long ray, so integrate up to its diameter and keep the rest clear.
fn suspended_along(eye: vec2<f32>, ray: vec2<f32>, slot: u32) -> f32 {
    if (slot != shallow.slots.x) {
        return 0.0;
    }
    let fraction = min(1.0, 1.415 * shallow.grid.w * shallow.grid.z / max(length(ray), 1.0e-4));
    let step = ray * (fraction * 0.25);
    return (shallow_load(eye + step * 0.5) + shallow_load(eye + step * 1.5)
        + shallow_load(eye + step * 2.5) + shallow_load(eye + step * 3.5)) * (fraction * 0.25);
}
