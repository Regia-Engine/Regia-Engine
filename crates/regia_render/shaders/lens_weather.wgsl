// SPDX-License-Identifier: MPL-2.0
// Rain and grit on the lens (ADR-16458, `regia_render::lens_weather`): droplets that refract the
// scene-referred HDR image and run along a wipe direction, and grit specks that dim it, drawn
// over a copy of the colour target before the post stack.
//
// Original code. Refraction by perturbing the texture coordinate that reads a copy of the frame is
// the screen-space technique of Sousa, "Generic Refraction Simulation", GPU Gems 2, ch. 19 (2005).
// A droplet on the glass acts as a small converging lens, which shows an inverted, reduced image
// of what lies behind it (Hecht, "Optics", § 5.2, thin lenses); here each droplet reads the copy
// at its centre minus `MAGNIFY` times the offset from that centre. Droplets and specks are placed
// per cell of a lattice by the `pcg3d` integer hash of Jarzynski and Olano, "Hash Functions for
// GPU Rendering", JCGT 9(3), 2020.
//
// The droplet lattice is aligned with the wipe direction and slides along it, so one axis of the
// lattice carries the motion; its rows repeat every `ROWS` and each droplet lives `CYCLES`
// lifetimes before its hash repeats, so the CPU can wrap both clocks without a visible jump.

/// Droplet lattice cells per viewport height (`DROP_CELLS` in `lens_weather/gpu.rs`).
const DROP_CELLS: f32 = 7.0;
/// Grit lattice cells per viewport height (`GRIT_CELLS` in `lens_weather/gpu.rs`).
const GRIT_CELLS: f32 = 48.0;
/// Droplet rows before the lattice's hash repeats (`ROWS` in `lens_weather/gpu.rs`).
const ROWS: i32 = 64;
/// Lifetimes before a droplet's hash repeats (`CYCLES` in `lens_weather/gpu.rs`).
const CYCLES: i32 = 64;
/// Fraction of droplet cells holding a droplet at `rain` 1.
const MAX_COVER: f32 = 0.85;
/// How far from its centre a droplet reads the frame, per unit of offset (inverted and reduced).
const MAGNIFY: f32 = 2.5;
/// Darkening at a droplet's rim, where the glancing surface reflects light away from the sensor.
const RIM_DARK: f32 = 0.45;
/// A running droplet's length over its width.
const STRETCH: f32 = 1.3;
/// Fraction of grit cells holding a speck.
const GRIT_SPECKS: f32 = 0.35;
/// Light a speck of full opacity absorbs at `grit` 1.
const GRIT_ABSORB: f32 = 0.7;
/// Fraction of the frame grit at 1 scatters into a veil over its neighbourhood.
const GRIT_HAZE: f32 = 0.15;
/// Reach of that veil, viewport heights.
const HAZE_RADIUS: f32 = 0.012;

struct WeatherParams {
    /// The view rectangle inside the colour target: x, y, w, h in pixels.
    viewport: vec4<f32>,
    /// rain, grit, the droplet lattice's slide (cells, wrapped to `ROWS`), the droplets' life clock
    /// (lifetimes, wrapped to `CYCLES`).
    weather: vec4<f32>,
    /// The wipe axis in viewport space (unit, y up); 1 when droplets run, 0 when they bead in
    /// place; unused.
    axis: vec4<f32>,
}

@group(0) @binding(0) var scene: texture_2d<f32>;
@group(0) @binding(1) var linear_clamp: sampler;
@group(0) @binding(2) var<uniform> params: WeatherParams;

struct FullOut {
    @builtin(position) pos: vec4<f32>,
}

@vertex
fn vs_main(@builtin(vertex_index) i: u32) -> FullOut {
    let p = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    return FullOut(vec4<f32>(p * 2.0 - 1.0, 0.0, 1.0));
}

/// The `pcg3d` hash (Jarzynski and Olano 2020): three well-mixed words from three.
fn pcg3d(input: vec3<u32>) -> vec3<u32> {
    var v = input * 1664525u + 1013904223u;
    v.x += v.y * v.z;
    v.y += v.z * v.x;
    v.z += v.x * v.y;
    v ^= v >> vec3<u32>(16u);
    v.x += v.y * v.z;
    v.y += v.z * v.x;
    v.z += v.x * v.y;
    return v;
}

/// Three hashes of a lattice cell and a salt, each in `0..1`.
fn hash3(cell: vec2<i32>, salt: u32) -> vec3<f32> {
    let h = pcg3d(vec3<u32>(bitcast<u32>(cell.x), bitcast<u32>(cell.y), salt));
    return vec3<f32>(h >> vec3<u32>(8u)) * (1.0 / 16777216.0);
}

/// `true` unless a component is NaN or infinite (a bit test: the compiler may assume finite
/// maths and fold `x != x`).
fn finite3(v: vec3<f32>) -> bool {
    return all((bitcast<vec3<u32>>(v) << vec3<u32>(1u)) < vec3<u32>(0xff000000u));
}

/// The colour of the copy at pixel position `px` of the target, clamped inside the viewport.
fn scene_at(px: vec2<f32>) -> vec3<f32> {
    let vp = params.viewport;
    let size = vec2<f32>(textureDimensions(scene, 0));
    let at = clamp(px, vp.xy + 0.5, vp.xy + vp.zw - 0.5);
    let c = textureSampleLevel(scene, linear_clamp, at / size, 0.0).rgb;
    return select(vec3<f32>(0.0), c, finite3(c));
}

/// A pixel position of the target for a point in viewport heights (y up).
fn to_pixel(p: vec2<f32>) -> vec2<f32> {
    let vp = params.viewport;
    return vec2<f32>(vp.x + p.x * vp.w, vp.y + vp.w - p.y * vp.w);
}

/// The nearest live droplet over point `p` (viewport heights, y up): its weight (0 when none), and
/// the colour it shows.
fn droplet(p: vec2<f32>, here: vec3<f32>) -> vec4<f32> {
    let rain = params.weather.x;
    let axis = params.axis.xy;
    let perp = vec2<f32>(axis.y, -axis.x);
    let moving = params.axis.z > 0.5;
    let slide = params.weather.z;
    let q = vec2<f32>(dot(p, perp), dot(p, axis)) * DROP_CELLS;
    let lattice = q - vec2<f32>(0.0, slide);
    let cell = floor(lattice);
    let size = mix(0.6, 1.0, rain);
    var best_w = 0.0;
    var best_center = vec2<f32>(0.0);
    var best_d = vec2<f32>(0.0);
    var best_rr = 1.0;
    for (var j = -1; j <= 1; j++) {
        for (var i = -1; i <= 1; i++) {
            let c = cell + vec2<f32>(f32(i), f32(j));
            let id = vec2<i32>(i32(c.x), ((i32(c.y) % ROWS) + ROWS) % ROWS);
            let seed = hash3(id, 0x51u);
            let life = params.weather.w + seed.x;
            let cycle = (i32(floor(life)) % CYCLES + CYCLES) % CYCLES;
            let age = fract(life);
            let roll = hash3(id, 0x100u + u32(cycle));
            if roll.x >= rain * MAX_COVER {
                continue;
            }
            let center = c + 0.5 + (roll.yz - 0.5) * 0.5;
            let radius = mix(0.15, 0.38, seed.y) * size;
            var d = lattice - center;
            if moving {
                d.y = d.y / STRETCH;
            }
            let rr = length(d) / radius;
            let alpha = smoothstep(0.0, 0.15, age) * (1.0 - smoothstep(0.75, 1.0, age));
            let w = alpha * (1.0 - smoothstep(0.8, 1.0, rr));
            if w > best_w {
                best_w = w;
                best_center = center;
                best_d = d;
                best_rr = rr;
            }
        }
    }
    if best_w <= 0.0 {
        return vec4<f32>(here, 0.0);
    }
    // The droplet's inverted, reduced image: the frame at the mirrored, farther point.
    let sample_q = best_center - best_d * MAGNIFY + vec2<f32>(0.0, slide);
    let sample_p = (sample_q.x * perp + sample_q.y * axis) / DROP_CELLS;
    let rim = 1.0 - RIM_DARK * smoothstep(0.55, 1.0, best_rr);
    return vec4<f32>(scene_at(to_pixel(sample_p)) * rim, best_w);
}

/// Opacity of the grit speck over point `p` (viewport heights), 0 on clean glass.
fn speck(p: vec2<f32>) -> f32 {
    let g = p * GRIT_CELLS;
    let cell = floor(g);
    var most = 0.0;
    for (var j = -1; j <= 1; j++) {
        for (var i = -1; i <= 1; i++) {
            let c = cell + vec2<f32>(f32(i), f32(j));
            let h = hash3(vec2<i32>(c), 0x6A17u);
            if h.x >= GRIT_SPECKS {
                continue;
            }
            let shape = hash3(vec2<i32>(c), 0x6A18u);
            let center = c + 0.5 + (h.yz - 0.5) * 0.6;
            let radius = mix(0.1, 0.35, shape.x);
            let rr = length(g - center) / radius;
            most = max(most, mix(0.3, 1.0, shape.y) * (1.0 - smoothstep(0.5, 1.0, rr)));
        }
    }
    return most;
}

@fragment
fn fs_main(in: FullOut) -> @location(0) vec4<f32> {
    let vp = params.viewport;
    let here4 = textureLoad(scene, vec2<i32>(in.pos.xy), 0);
    var color = here4.rgb;
    let p = vec2<f32>(in.pos.x - vp.x, vp.y + vp.w - in.pos.y) / vp.w;
    let rain = params.weather.x;
    let grit = params.weather.y;
    if rain > 0.0 {
        let found = droplet(p, color);
        if found.w > 0.0 {
            color = mix(color, found.rgb, found.w);
        }
    }
    if grit > 0.0 {
        let r = HAZE_RADIUS * vp.w;
        let veil = 0.25 * (scene_at(in.pos.xy + vec2<f32>(r, 0.0)) + scene_at(in.pos.xy - vec2<f32>(r, 0.0))
            + scene_at(in.pos.xy + vec2<f32>(0.0, r)) + scene_at(in.pos.xy - vec2<f32>(0.0, r)));
        color = mix(color, veil, grit * GRIT_HAZE);
        color = color * (1.0 - grit * GRIT_ABSORB * speck(p));
    }
    return vec4<f32>(color, here4.a);
}
