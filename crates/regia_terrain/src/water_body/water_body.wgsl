// SPDX-License-Identifier: MIT
// Portions ported from Swash (https://github.com/zicore/swash, commit 339d120),
// Copyright (c) 2026 Zicore, MIT licence.
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND,
// EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
// MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT.
// IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
// DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR
// OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE
// OR OTHER DEALINGS IN THE SOFTWARE.
//
// Water bodies in the runtime frame (ADR-1399). Drawn by `WaterRenderer`'s translucent layer after
// the opaque frame, with the scene depth bound read-only (depth compare Always: the depth test is
// done here, so the wet band beside a stream can darken banks that stand in front of the surface).
//
// Two compositions:
// - composite (High, Ultra): the frame's colour copy is sampled for refraction and screen-space
//   reflection; the output replaces the pixel (premultiplied, alpha = waterline fade);
// - blend (Low, or no copy): the surface adds reflection and in-scatter and covers the bed by the
//   Beer-Lambert opacity through fixed-function blending.
// Colours are radiance times `out_scale` (the frame's pre-exposure on an HDR frame). On a display
// pass (mode.w > 0) they are tonemapped with 1 - exp(-x) and, for a display-encoded target, gamma
// encoded.
//
// Sources (docs/provenance.md, ADR-1399): flow maps after Vlachos 2010; LEAN-style roughness from
// the stored mean squared slope (Olano & Baker 2010); Schlick Fresnel; GGX with Smith G (Walter et
// al. 2007); Beer-Lambert transmittance and single scattering in a homogeneous medium (PBR 3rd ed.
// § 11.1); potential flow around a cylinder; standing waves at the deep-water wavelength
// 2 pi v^2 / g; the Kelvin wake half-angle (asin 1/3).
//
// Swell (ADR-1620): trochoidal waves (Gerstner 1802; Fournier & Reeves 1986; Tessendorf 2001;
// Finch 2004) with deep-water dispersion, on a camera-centered ring grid (after Losasso & Hoppe
// 2004). The CPU mirror is `swell.rs` (`SwellInstant::grid_offset`, `SwellInstant::sample`) and
// `gpu.rs` (`ring_vertex`); crest foam from the Jacobian of the horizontal map (Tessendorf 2001).
//
// FFT ocean (ADR-1969): tiling maps from the compute pass `water_ocean.wgsl`, read with
// `textureLoad`, blended by the depth with the shoaled swell. The CPU mirror is `ocean.rs`
// (`OceanFrame::grid_offset`, `OceanFrame::sample`, `FftOcean::shore_weight`).
//
// Lava (ADR-14606): a body with lava on is opaque, self-lit molten rock. Crust plates from cellular
// noise (Worley 1996; F2 - F1 is small along the cell borders, where the melt shows), advected by
// the flow in two crossfaded layers (Vlachos 2010) on their own long cycle; PCG hash (Jarzynski &
// Olano 2020). The CPU mirror is `lava.rs` (`lava_heat`, `LavaLook::heat_flowing`).

struct Frame {
    view_proj: mat4x4<f32>,
    inv_view_proj: mat4x4<f32>,
    // xyz eye, w wrapped seconds
    eye: vec4<f32>,
    // xyz toward the sun, w sun illuminance x out_scale (0: no sun)
    sun_dir: vec4<f32>,
    // rgb sun colour, w ambient (sky) illuminance x out_scale
    sun_color: vec4<f32>,
    // rgb zenith radiance x out_scale
    sky_zenith: vec4<f32>,
    // rgb horizon radiance x out_scale
    sky_horizon: vec4<f32>,
    // width, height, 1/width, 1/height
    screen: vec4<f32>,
    // near, far, tan(fov_y / 2), height of the water surface above the eye's xz when the eye is
    // under water (ADR-2342; 0 otherwise)
    depth: vec4<f32>,
    // flow phase a, phase b, weight a, cycle seconds
    flow: vec4<f32>,
    // coarse phase, coarse weight, coarse cycle seconds, two ripple scales at the frame's tier (1) or
    // one (0); each body draws its own tier's scales (`Body::tier`, ADR-14609)
    coarse: vec4<f32>,
    // ripple scroll in tiles: layer a xy, layer b zw
    scroll: vec4<f32>,
    // x the scene copy is bound (1) or not (0), y reflection steps, z obstacles bound, w display
    // pass (0 HDR, 1 linear display target, 2 display-encoded target); a body's path and ray steps
    // come from its own `Body::tier` (ADR-14609)
    mode: vec4<f32>,
    // x hit refinement steps, y sun shadow steps (both at the frame's tier), z debug view (0 off, 1 transmitted, 2 reflected,
    // 3 normal, 4 Fresnel, 5 foam (r) and ice (g)), w the underwater view (ADR-2342): 0 off (the
    // surface is not drawn from below), 1 on with the eye above water, body slot + 2 with the eye
    // under that body's surface
    misc: vec4<f32>,
    // The frame's extra directional lights (ADR-10495; rows as ADR-7211 packs them): per slot the
    // travel direction (w 1 = on), then linear colour x lux x out_scale (w the light's shadow tile
    // code, ADR-10214: 0 unshadowed, else first tile + 1 + 256 x (cascades - 1))
    extra_dir: array<vec4<f32>, 6>,
    // xyz the bodies' origin offset (the frame's world = body space - xyz, spec 78 § 12.2), w the
    // lit slots (0: the extra lights are skipped)
    extra_origin: vec4<f32>,
    // Lava crust layers (ADR-14606): phase a, phase b, weight a, w out_scale
    lava: vec4<f32>,
    // The planar reflection (ADR-14835): clip space of the mirrored view from the frame's world
    // (the left-right flip included; zero without one)
    planar_clip: mat4x4<f32>,
    // its plane in the frame's world: normal xyz, w = dot(normal, p) on the plane
    planar_plane: vec4<f32>,
    // x 0 off, 1 planar blended with valid SSR (ADR-15932), 2 planar replaces SSR; y texel ->
    // radiance x out_scale factor; z ripple distortion (m); w the table slots sampling it (bit per
    // slot)
    planar_misc: vec4<f32>,
    // Forward height/linear fog parameters (`FogSettings::params_vec4`, ADR-15783)
    fog_params: vec4<f32>,
    // Forward fog color (`FogSettings::color_vec4`; w > 0.5 analytic sky in-scatter)
    fog_color: vec4<f32>,
    // x scene exposure multiplier for flat fog, y procedural SKY_IBL_SCALE, zw unused
    fog_misc: vec4<f32>,
    // x 1 outdoor aerial LUT active, y 1 outdoor froxel fog active,
    // z 1 contact-ripple map (ADR-16548), w that map's half extent (m). zw stay 0 when no sprite is live.
    fog_outdoor: vec4<f32>,
    // Froxel grid dimensions (x, y, z, 0)
    fog_froxel_grid: vec4<f32>,
    // Froxel depth range (near, far, 0, 0)
    fog_froxel_range: vec4<f32>,
    // World displacement (ADR-16462): x the waves drawn (0 at rest), then two rows per wave:
    // (center x, center z, radius, amplitude) and (half width, previous radius, previous amplitude, 0).
    world_head: vec4<u32>,
    world_waves: array<vec4<f32>, 64>,
    // Swash shore-strip handover (ADR-16528): origin xy, span xy (span_x == 0 when swash off)
    swash_rect: vec4<f32>,
    // Swash orientation and fade: cos_yaw, sin_yaw, half_cell_m, fade_in (0..1)
    swash_frame: vec4<f32>,
    // Effective four-edge fade margins in meters: neg_x, pos_x, neg_z, pos_z
    swash_margins: vec4<f32>,
}

struct Body {
    // rgb absorption (1/m), w scattering (1/m)
    absorption: vec4<f32>,
    // rgb scatter albedo, w roughness
    scatter: vec4<f32>,
    // normal strength, ripple tile (m), refraction, foam
    surface: vec4<f32>,
    // wet height (m), wet width (m), wet darkening, glint
    wet: vec4<f32>,
    // ice width (m), ice max depth (m), ice on (1), clarity
    ice: vec4<f32>,
    // rgb ice albedo
    ice_color: vec4<f32>,
    // caustics (ADR-2432): x strength (0: off, also on a tier that compiles the pass out),
    // y pattern scale, z chromatic spread, w shaft march steps (0: no shafts)
    caustic: vec4<f32>,
    // Lava (ADR-14606): rgb hottest radiance (cd/m2), w crust plate size (m; 0: the body is water)
    lava_emit: vec4<f32>,
    // rgb crust albedo, w crust coverage
    lava_crust: vec4<f32>,
    // rgb temperature-ramp exponents, w crust glow
    lava_ramp: vec4<f32>,
    // Far field (ADR-14653): rgb mean of heat^ramp over the pattern, w mean crust cover
    lava_mean: vec4<f32>,
    // the body's drawn tier (ADR-14609): x path (0 Low blend, 1 Low one-tap refraction, 2 the
    // composite of High and Ultra), y reflection march steps, z sun shadow steps, w obstacle budget
    tier: vec4<f32>,
    // Sun glitter strength (x), geometric mesh normal flag (y).
    glitter: vec4<f32>,
}

struct Bodies {
    b: array<Body, 16>,
}

struct Obstacles {
    // x, z, radius, strength
    o: array<vec4<f32>, 64>,
}

@group(0) @binding(0) var<uniform> frame: Frame;
@group(0) @binding(1) var<uniform> bodies: Bodies;
@group(0) @binding(2) var<uniform> obstacles: Obstacles;
@group(0) @binding(3) var depth_tex: texture_depth_2d;
@group(0) @binding(4) var scene_tex: texture_2d<f32>;
@group(0) @binding(5) var ripple_tex: texture_2d<f32>;
@group(0) @binding(6) var ripple_samp: sampler;
@group(0) @binding(7) var clamp_samp: sampler;

struct SwellBody {
    // x first wave in the table, y waves, z crest foam strength, w foam onset (1 - J)
    header: vec4<f32>,
    // rest rectangle: center x, center z, half x, half z
    rect: vec4<f32>,
    // x still level, y 1 = drawn on the ring grid with this swell, z 1 = rides the frame's ocean
    level: vec4<f32>,
}

struct Swell {
    // ring grid center x, z (the camera snapped to two cells), finest cell (m), inner half size (m)
    grid: vec4<f32>,
    b: array<SwellBody, 16>,
    // per wave: (k x, k z, A, H), then (phase at the grid center, omega, phase at the shore datum, 0)
    w: array<vec4<f32>, 256>,
    // shifts of the ring boundaries, two per vec4 (per-ring snap, ADR-2342)
    shifts: array<vec4<f32>, 10>,
}

@group(0) @binding(8) var<uniform> swell: Swell;

// Shore fields (spec 87, ADR-1828): per texel the depth (x), the signed shoreline distance (y),
// the travel time (z) and the crest direction angle (w), one layer per field; High and Ultra only
// (Low binds none).
struct Shore {
    // per field: (origin x, origin z, cell, level), (texels x, texels z, 0, 0)
    f: array<vec4<f32>, 8>,
    // field + 1 of each body slot (0: none), four slots per vec4
    map: array<vec4<f32>, 4>,
    // Travel-time blend, live wake count, lava slot mask, reserved.
    flags: vec4<f32>,
    // Origin, decayed amplitude and k, then direction, crest travel and foam scale.
    wakes: array<vec4<f32>, 512>,
}

@group(0) @binding(9) var shore_tex: texture_2d_array<f32>;
@group(0) @binding(10) var<uniform> shore: Shore;

// The frame's FFT ocean (ADR-1969): two layers per band in one array, layer 0 (Dx, h, Dz, Dxz) and
// layer 1 (hx, hz, Dxx, Dzz); a 1 x 1 stand-in when no ocean is drawn.
struct Ocean {
    // x bands, y crest foam strength, z foam onset (1 - J), w 1 = the array holds a lingering-foam
    // history layer per band after the maps (ADR-2843)
    header: vec4<f32>,
    // x depth that carries the whole ocean, y depth that carries none, z 1 = rescale the whitecaps
    // by the deviation the faded bands lost (ADR-2843), w 1 = the far-sea tile blend (ADR-16498)
    shore: vec4<f32>,
    // wind for the sun glitter (ADR-16318): x speed (m/s), yz the (unit) direction the wind blows
    // toward on world x, z, w 1 = lace and raft foam (ADR-16498). 0 while no ocean is drawn.
    wind: vec4<f32>,
    // per band: (grid center u, v in tiles, 1 / tile, texels), (fade wave number, mean square slope, 0, 0)
    band: array<vec4<f32>, 6>,
}

@group(0) @binding(11) var ocean_tex: texture_2d_array<f32>;
@group(0) @binding(12) var<uniform> ocean: Ocean;

// Contact-ripple slopes (ADR-16548): rg is (dh/dx, dh/dz). Sampled only when fog_outdoor.z > 0.5.
// Ported from Wicked Engine (https://github.com/turanszkij/WickedEngine) commit d801e9eab2.
// The ring is procedural; the source image is not used.
@group(0) @binding(13) var contact_tex: texture_2d<f32>;

const PI: f32 = 3.14159265;
const TAU: f32 = 6.2831853;
const GRAVITY: f32 = 9.81;
const WATER_IOR: f32 = 1.333;
const WATER_F0: f32 = 0.020373;
const ICE_F0: f32 = 0.0175;
const SLOPE_RANGE: f32 = 1.0;
const SLOPE_SQ_RANGE: f32 = 0.5;
// tan(asin(1/3)): the Kelvin wake half-angle.
const KELVIN_TAN: f32 = 0.35355;
const PLANE_HALF_WIDTH: f32 = 1.0e8;
const MAX_SWELL_WAVES: u32 = 32u;
const FOAM_RAMP: f32 = 0.3;
const SHORE_DEEP: f32 = 1.0e30;
const BREAKING_INDEX: f32 = 0.78;
const SHOAL_MAX: f32 = 2.0;
const DEEP_KH: f32 = 6.2831853;
const MIN_KH: f32 = 0.0001;
const BREAKER_ONSET: f32 = 0.7;
// Meters out from the shoreline the refraction blend reaches (CPU: `shore::SHORE_REFRACT_BAND`).
const SHORE_REFRACT_BAND: f32 = 200.0;
// Seconds per lava crust cycle (`lava.rs` LAVA_CYCLE_SECS).
const LAVA_CYCLE_SECS: f32 = 12.8;
// World offset of the second crust layer (`lava.rs` LAYER_B_OFFSET).
const LAVA_LAYER_B: vec2<f32> = vec2<f32>(17.3, 5.9);

struct VsIn {
    @location(0) position: vec3<f32>,
    @location(1) body: u32,
    @location(2) flow: vec2<f32>,
    @location(3) right: vec2<f32>,
    @location(4) lateral: f32,
    @location(5) half_width: f32,
    @location(6) ripple: vec2<f32>,
    @location(7) grade: f32,
}

struct VsOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) world: vec3<f32>,
    @location(1) @interpolate(flat) body: u32,
    @location(2) flow: vec2<f32>,
    @location(3) right: vec2<f32>,
    @location(4) lateral: f32,
    @location(5) half_width: f32,
    @location(6) ripple: vec2<f32>,
    // Waves use offsets from the snapped grid. A mesh carries its triangle height in x.
    @location(7) rest: vec2<f32>,
    // Wakes are added after the wet surface is selected, just as in the CPU query.
    @location(8) rise: f32,
    // Ribbons: rise of the surface along the flow (m per m in plan); 0 on every other body.
    @location(9) grade: f32,
}

// Displacement a wave of wave number `k` keeps on cells of `cell` meters: 1 from four vertices per
// wavelength, 0 at two (CPU: `water::vertex_wave_fade`).
fn wave_fade(cell: f32, k: f32) -> f32 {
    return clamp(2.0 - 2.0 * cell * k / PI, 0.0, 1.0);
}

// The cell the grid fades waves by at offset `local` from its center (CPU: `ring_fade_cell`).
fn ring_cell(local: vec2<f32>) -> f32 {
    let d = max(abs(local.x), abs(local.y));
    return swell.grid.z * max(2.0 * d / max(swell.grid.w, 1.0e-6), 1.0);
}

// The shore field of body slot `b`, or -1 (CPU: the body's `WaterShore`, tier and switch).
fn shore_field(b: u32) -> i32 {
    return i32(shore.map[b / 4u][b % 4u]) - 1;
}

struct WaveBed {
    sample: vec4<f32>,
    dir: vec2<f32>,
    dt: vec2<f32>,
    weight: f32,
    slope: f32,
}

// Decode before interpolating, so a crest crossing the angle seam still travels west.
fn shore_dir(angle: f32) -> vec2<f32> {
    // The unfiltered angle reserves negative zero for a missing direction.
    return select(vec2<f32>(cos(angle), sin(angle)), vec2<f32>(0.0), bitcast<u32>(angle) == 0x80000000u);
}

// Depth, signed distance, travel time and their local gradients from a single footprint.
fn shore_at(f: i32, p: vec2<f32>, turn: bool) -> WaveBed {
    let deep = WaveBed(vec4<f32>(SHORE_DEEP, SHORE_DEEP, 0.0, 0.0), vec2<f32>(0.0), vec2<f32>(0.0), 0.0, 0.0);
    if (f < 0) {
        return deep;
    }
    let a = shore.f[2u * u32(f)];
    let sz = shore.f[2u * u32(f) + 1u];
    let u = (p.x - a.x) / a.z;
    let v = (p.y - a.y) / a.z;
    if (!(u >= 0.0 && v >= 0.0 && u <= sz.x - 1.0 && v <= sz.y - 1.0)) {
        return deep;
    }
    let i0 = min(floor(u), sz.x - 2.0);
    let j0 = min(floor(v), sz.y - 2.0);
    let fu = u - i0;
    let fv = v - j0;
    let c = vec2<i32>(i32(i0), i32(j0));
    let t00 = textureLoad(shore_tex, c, f, 0);
    let t10 = textureLoad(shore_tex, c + vec2<i32>(1, 0), f, 0);
    let t01 = textureLoad(shore_tex, c + vec2<i32>(0, 1), f, 0);
    let t11 = textureLoad(shore_tex, c + vec2<i32>(1, 1), f, 0);
    let top = t00 + (t10 - t00) * fu;
    let bottom = t01 + (t11 - t01) * fu;
    let data = top + (bottom - top) * fv;
    if (turn && data.y < SHORE_REFRACT_BAND) {
        let dx = ((t10 - t00) + ((t11 - t01) - (t10 - t00)) * fv) / a.z;
        let dz = (bottom - top) / a.z;
        let uphill = -vec2<f32>(dx.x, dz.x);
        let slope = length(uphill);
        let t = mix(shore_dir(t00.w), shore_dir(t10.w), fu);
        let b = mix(shore_dir(t01.w), shore_dir(t11.w), fu);
        let dir = mix(t, b, fv);
        let target_dir = select(uphill, dir, length(dir) > 1.0e-6);
        if (length(target_dir) > 1.0e-6) {
            let weight = shore_refract_weight(max(0.0, data.y));
            return WaveBed(data, normalize(target_dir), vec2<f32>(dx.z, dz.z), weight, slope);
        }
    }
    return WaveBed(data, vec2<f32>(0.0), vec2<f32>(0.0), 0.0, 0.0);
}

fn shore_sample(f: i32, p: vec2<f32>) -> vec4<f32> {
    return shore_at(f,p,false).sample;
}

// How far the swell blends toward the travel-time field `distance` meters out from the shoreline
// (CPU: `shore::shore_refract_weight`).
fn shore_refract_weight(distance: f32) -> f32 {
    if (!(distance >= 0.0)) {
        return 0.0;
    }
    return 1.0 - smoothstep(0.0, SHORE_REFRACT_BAND, distance);
}

// Linear theory's shoaling coefficient (CPU: `shore::shoal_coefficient`).
fn shoal_coefficient(k: f32, h: f32) -> f32 {
    let kh = max(k * h, MIN_KH);
    if (kh >= DEEP_KH) {
        return 1.0;
    }
    let two = 2.0 * kh;
    let n = 1.0 + two / sinh(two);
    return 1.0 / sqrt(tanh(kh) * n);
}

// A wave's amplitude scale at depth `h` (x) and its shoaled amplitude over the breaking cap (y)
// (CPU: `shore::shoal_scale`).
fn shoal_scale(k: f32, a: f32, h: f32) -> vec2<f32> {
    if (!(h > 0.0)) {
        return vec2<f32>(0.0, 1.0);
    }
    let ks = shoal_coefficient(k, h);
    let cap = 0.5 * BREAKING_INDEX * h;
    if (!(a > 0.0)) {
        return vec2<f32>(min(ks, SHOAL_MAX), 0.0);
    }
    return vec2<f32>(clamp(min(ks, cap / a), 0.0, SHOAL_MAX), ks * a / cap);
}

// Breaker foam (CPU: `shore::breaker_foam`).
fn breaker_foam(ratio: f32) -> f32 {
    return smoothstep(BREAKER_ONSET, 1.0, ratio);
}

// Shore foam over a band `band` meters out from the shoreline (CPU: `shore::shore_foam`).
fn shore_foam(distance: f32, band: f32) -> f32 {
    if (!(distance >= 0.0) || !(band > 0.0)) {
        return 0.0;
    }
    return 1.0 - smoothstep(0.0, band, distance);
}

fn swash_smootherstep(t: f32) -> f32 {
    let s = clamp(t, 0.0, 1.0);
    return clamp(s * s * s * (s * (s * 6.0 - 15.0) + 10.0), 0.0, 1.0);
}

// Four-edge C2 swash handover weight at world `p` (ADR-16528; CPU: `SwashConfig::edge_fade`).
fn swash_strip_weight(p: vec2<f32>) -> f32 {
    let fade_in = frame.swash_frame.w;
    if (fade_in <= 0.0 || frame.swash_rect.z <= 0.0 || frame.swash_rect.w <= 0.0) {
        return 0.0;
    }
    let eps = 2.0e-4 * frame.swash_frame.z;
    let hx = 0.5 * frame.swash_rect.z - frame.swash_frame.z - eps;
    let hz = 0.5 * frame.swash_rect.w - frame.swash_frame.z - eps;
    if (hx <= 0.0 || hz <= 0.0) {
        return 0.0;
    }
    let d = p - frame.swash_rect.xy;
    let c = frame.swash_frame.x;
    let s = frame.swash_frame.y;
    let lx = d.x * c + d.y * s;
    let lz = -d.x * s + d.y * c;
    if (abs(lx) >= hx || abs(lz) >= hz) {
        return 0.0;
    }
    let m = frame.swash_margins;
    let wx = swash_smootherstep((lx + hx) / max(m.x, 1e-4))
           * swash_smootherstep((hx - lx) / max(m.y, 1e-4));
    let wz = swash_smootherstep((lz + hz) / max(m.z, 1e-4))
           * swash_smootherstep((hz - lz) / max(m.w, 1e-4));
    return wx * wz * fade_in;
}

// Finite-depth dispersion, the same Eckart estimate and Newton step as shore::wave_number.
fn bed_wave_number(omega: f32, depth: f32) -> f32 {
    let k0 = omega * omega / GRAVITY;
    let h = max(depth,0.01);
    let k = k0 / sqrt(tanh(k0 * h));
    let t = tanh(k*h);
    let f = GRAVITY * k * t - omega * omega;
    return k - f / (GRAVITY * (t + k * h * (1.0 - t * t)));
}

struct SwellPoint {
    offset: vec3<f32>,
    dx: vec3<f32>,
    dz: vec3<f32>,
    ratio: f32,
}

// Displacement and both tangents share the phases and envelopes (SwellInstant::evaluate).
fn swell_at(b: u32, l: vec2<f32>, cell: f32, bed: WaveBed) -> SwellPoint {
    let first = u32(swell.b[b].header.x);
    let count = u32(swell.b[b].header.y);
    var offset = vec3<f32>(0.0);
    var ratio = 0.0;
    var dx = vec3<f32>(1.0, 0.0, 0.0);
    var dz = vec3<f32>(0.0, 0.0, 1.0);
    let h = bed.sample.x;
    for (var i = 0u; i < MAX_SWELL_WAVES; i = i + 1u) {
        if (i >= count) {
            break;
        }
        let a = swell.w[min(2u * (first + i), 254u)];
        let p = swell.w[min(2u * (first + i) + 1u, 255u)];
        let k = max(length(a.xy), 1.0e-6);
        let fade = wave_fade(cell,k);
        var dir = a.xy/k;
        let th = dot(a.xy,l) + p.x;
        var s = sin(th);
        var c = cos(th);
        var ds = a.xy*c;
        var dc = -a.xy*s;
        let shoal = shoal_scale(k,a.z,h);
        ratio = max(ratio,shoal.y);
        var amplitude = fade*shoal.x*a.z;
        var horizontal = fade*shoal.x*a.w;
        let weight = bed.weight;
        if (weight > 0.0) {
            let travel = p.z - p.y * bed.sample.z;
            let st = sin(travel);
            let ct = cos(travel);
            s = (1.0-weight)*s + weight*st;
            c = (1.0-weight)*c + weight*ct;
            let grad = -p.y * bed.dt;
            ds = (1.0-weight)*ds + weight*grad*ct;
            dc = (1.0-weight)*dc - weight*grad*st;
            let ci = clamp(dot(dir,bed.dir),0.0,1.0);
            let speed = min(k/bed_wave_number(p.y,h),1.0);
            let transmitted = sqrt(max(0.0,1.0-(1.0-ci*ci)*speed*speed));
            let approaching = weight*smoothstep(0.0,0.25,ci);
            let focus = 1.0 + approaching*(sqrt(max(ci,0.05)/max(transmitted,0.05))-1.0);
            horizontal *= focus * (1.0 + weight*(speed-1.0));
            let beach = smoothstep(0.005,0.03,bed.slope)*(1.0-smoothstep(0.5,1.0,bed.slope));
            let rise = min(bed.slope * sqrt(2.0 * a.z * TAU / k),a.z);
            let strip = 1.0-smoothstep(0.0,max(rise,1.0e-6),max(-h,0.5*h));
            amplitude = max(amplitude * focus,fade*approaching*beach*rise*strip);
            let bent = dir + (bed.dir-dir)*weight;
            if (length(bent) > 1.0e-6) {
                dir = normalize(bent);
            }
        }
        let orbit = select(horizontal * dir, vec2<f32>(0.0), swell.b[b].level.y > 1.5);
        offset += vec3<f32>(orbit.x*c,amplitude*s,orbit.y*c);
        dx += vec3<f32>(orbit.x*dc.x,amplitude*ds.x,orbit.y*dc.x);
        dz += vec3<f32>(orbit.x*dc.y,amplitude*ds.y,orbit.y*dc.y);
    }
    return SwellPoint(offset, dx, dz, ratio);
}

fn swell_frame(point: SwellPoint) -> vec4<f32> {
    let n = normalize(cross(point.dz,point.dx));
    let ny = max(n.y,0.05);
    return vec4<f32>(-n.x / ny, -n.z / ny, point.dx.x * point.dz.z - point.dx.z * point.dz.x, point.ratio);
}

// The ocean's share at depth `h` for body `b` (CPU: `FftOcean::shore_weight`); 0 off the ocean.
fn ocean_weight(b: u32, h: f32) -> f32 {
    if (swell.b[b].level.z < 0.5 || !(h > 0.0)) {
        return 0.0;
    }
    let span = max(ocean.shore.x - ocean.shore.y, 1.0e-3);
    let x = clamp((h - ocean.shore.y) / span, 0.0, 1.0);
    return x * x * (3.0 - 2.0 * x);
}

// Band `band`'s value in `layer` at the rest point `l` (meters from the grid center), bilinear
// between texels, wrapping (CPU: `BilinearCell`).
fn ocean_load(band: u32, layer: i32, l: vec2<f32>) -> vec4<f32> {
    let a = ocean.band[2u * band];
    let uv = fract(a.xy + l * a.z) * a.w;
    let c = floor(uv);
    let f = uv - c;
    let mask = i32(a.w) - 1;
    let i0 = i32(c.x) & mask;
    let j0 = i32(c.y) & mask;
    let i1 = (i0 + 1) & mask;
    let j1 = (j0 + 1) & mask;
    let page = 2 * i32(band) + layer;
    let t00 = textureLoad(ocean_tex, vec2<i32>(i0, j0), page, 0);
    let t10 = textureLoad(ocean_tex, vec2<i32>(i1, j0), page, 0);
    let t01 = textureLoad(ocean_tex, vec2<i32>(i0, j1), page, 0);
    let t11 = textureLoad(ocean_tex, vec2<i32>(i1, j1), page, 0);
    let top = t00 + (t10 - t00) * f.x;
    let bottom = t01 + (t11 - t01) * f.x;
    return top + (bottom - top) * f.y;
}

// PCG mix of an i32 cell (CPU: `ocean_filter::ocean_hash`). Top 24 bits, so each component is in
// [0, 1).
fn ocean_hash(cell: vec2<i32>) -> vec2<f32> {
    var v = bitcast<vec2<u32>>(cell) * 1664525u + 1013904223u;
    v.x = v.x + v.y * 1664525u;
    v.y = v.y + v.x * 1664525u;
    v = v ^ (v >> vec2<u32>(16u));
    v.x = v.x + v.y * 1664525u;
    v.y = v.y + v.x * 1664525u;
    v = v ^ (v >> vec2<u32>(16u));
    return vec2<f32>(v >> vec2<u32>(8u)) / 16777216.0;
}

const TILE_CELL_SCALE: f32 = 1.31;
const TILE_WEIGHT_CUT: f32 = 0.22;

// Triangle-grid weights at world `p` for band `band` (CPU: `tile_blend`). xyz are the L2 weights.
// w is 1 on the upper triangle. The finest band never calls this.
fn ocean_blend_weight(p: vec2<f32>, cycles: f32, band: u32) -> vec4<f32> {
    let q = p * cycles * TILE_CELL_SCALE;
    let skewed = vec2<f32>(q.x - 0.57735027 * q.y, 1.15470054 * q.y);
    let f = fract(skewed);
    let third = 1.0 - f.x - f.y;
    let upper = third < 0.0;
    let bary = select(vec3<f32>(third, f.y, f.x), vec3<f32>(-third, 1.0 - f.y, 1.0 - f.x), upper);
    let cut = max(bary - vec3<f32>(TILE_WEIGHT_CUT), vec3<f32>(0.0));
    let len = length(cut);
    let w = select(vec3<f32>(1.0, 0.0, 0.0), cut / len, len > 1.0e-6);
    return vec4<f32>(w, select(0.0, 1.0, upper));
}

// World-metre offset of tap `tap` (CPU: `TileBlend::offset`).
fn ocean_blend_offset(p: vec2<f32>, cycles: f32, band: u32, tap: u32, upper: bool) -> vec2<f32> {
    let q = p * cycles * TILE_CELL_SCALE;
    let skewed = vec2<f32>(q.x - 0.57735027 * q.y, 1.15470054 * q.y);
    let base = vec2<i32>(i32(floor(skewed.x)), i32(floor(skewed.y)))
        + vec2<i32>(i32(band) * 5209, i32(band) * 8087);
    var corner = vec2<i32>(0, 0);
    if (tap == 0u) {
        corner = select(vec2<i32>(0, 0), vec2<i32>(1, 1), upper);
    } else if (tap == 1u) {
        corner = select(vec2<i32>(0, 1), vec2<i32>(1, 0), upper);
    } else {
        corner = select(vec2<i32>(1, 0), vec2<i32>(0, 1), upper);
    }
    return ocean_hash(base + corner) / max(cycles, 1.0e-8);
}

// L2 mix of three taps of one layer. `l` is metres from the grid center; `world` is hashed.
fn ocean_blend_layer(band: u32, layer: i32, l: vec2<f32>, world: vec2<f32>) -> vec4<f32> {
    let cycles = ocean.band[2u * band].z;
    let packed = ocean_blend_weight(world, cycles, band);
    let upper = packed.w > 0.5;
    var sum = vec4<f32>(0.0);
    if (packed.x > 0.0) {
        sum = sum + packed.x * ocean_load(band, layer, l + ocean_blend_offset(world, cycles, band, 0u, upper));
    }
    if (packed.y > 0.0) {
        sum = sum + packed.y * ocean_load(band, layer, l + ocean_blend_offset(world, cycles, band, 1u, upper));
    }
    if (packed.z > 0.0) {
        sum = sum + packed.z * ocean_load(band, layer, l + ocean_blend_offset(world, cycles, band, 2u, upper));
    }
    return sum;
}

// Trace of the mixture covariance of the three slope taps (CPU: `slope_covariance`).
fn slope_cov_trace(band: u32, l: vec2<f32>, world: vec2<f32>) -> f32 {
    let cycles = ocean.band[2u * band].z;
    let packed = ocean_blend_weight(world, cycles, band);
    let upper = packed.w > 0.5;
    let w = packed.xyz;
    let sumw = w.x + w.y + w.z;
    if (!(sumw > 1.0e-6)) {
        return 0.0;
    }
    let p = w / sumw;
    let s0 = ocean_load(band, 1, l + ocean_blend_offset(world, cycles, band, 0u, upper)).xy;
    let s1 = ocean_load(band, 1, l + ocean_blend_offset(world, cycles, band, 1u, upper)).xy;
    let s2 = ocean_load(band, 1, l + ocean_blend_offset(world, cycles, band, 2u, upper)).xy;
    let mean = s0 * p.x + s1 * p.y + s2 * p.z;
    let d0 = s0 - mean;
    let d1 = s1 - mean;
    let d2 = s2 - mean;
    let xx = p.x * d0.x * d0.x + p.y * d1.x * d1.x + p.z * d2.x * d2.x;
    let zz = p.x * d0.y * d0.y + p.y * d1.y * d1.y + p.z * d2.y * d2.y;
    return xx + zz;
}

// Displacement of the rest point `l` by the ocean's bands, each faded on cells of `cell` meters
// (CPU: `OceanFrame::grid_offset`, or `grid_offset_blended` when `shore.w` is on).
fn ocean_offset(l: vec2<f32>, cell: f32) -> vec3<f32> {
    var o = vec3<f32>(0.0);
    let bands = u32(ocean.header.x);
    let blend = ocean.shore.w > 0.5;
    let world = swell.grid.xy + l;
    for (var b = 0u; b < 3u; b = b + 1u) {
        if (b >= bands) {
            break;
        }
        let fade = wave_fade(cell, ocean.band[2u * b + 1u].x);
        if (fade > 0.0) {
            if (blend && b + 1u < bands) {
                o = o + fade * ocean_blend_layer(b, 0, l, world).xyz;
            } else {
                o = o + fade * ocean_load(b, 0, l).xyz;
            }
        }
    }
    return o;
}

// The ocean's slope (dh/dx, dh/dz), its Jacobian (z) and the mean square slope the faded bands
// lost (w) at the rest point `l`, bands faded on `footprint` meters per pixel (CPU:
// `OceanFrame::sample`, unfaded). With the tile blend on, `w` also gains the trace of the
// between-tap slope covariance, scaled by `fade²` (roughness only, not the mean normal).
fn ocean_frame(l: vec2<f32>, footprint: f32) -> vec4<f32> {
    var dpdx = vec3<f32>(1.0, 0.0, 0.0);
    var dpdz = vec3<f32>(0.0, 0.0, 1.0);
    var lost = 0.0;
    let bands = u32(ocean.header.x);
    let blend = ocean.shore.w > 0.5;
    let world = swell.grid.xy + l;
    for (var b = 0u; b < 3u; b = b + 1u) {
        if (b >= bands) {
            break;
        }
        let m = ocean.band[2u * b + 1u];
        let fade = wave_fade(footprint, m.x);
        lost = lost + (1.0 - fade * fade) * m.y;
        if (fade > 0.0) {
            var t0 = vec4<f32>(0.0);
            var t1 = vec4<f32>(0.0);
            if (blend && b + 1u < bands) {
                t0 = ocean_blend_layer(b, 0, l, world);
                t1 = ocean_blend_layer(b, 1, l, world);
                lost = lost + fade * fade * slope_cov_trace(b, l, world);
            } else {
                t0 = ocean_load(b, 0, l);
                t1 = ocean_load(b, 1, l);
            }
            dpdx = dpdx + fade * vec3<f32>(t1.z, t1.x, t0.w);
            dpdz = dpdz + fade * vec3<f32>(t0.w, t1.y, t1.w);
        }
    }
    let n = normalize(cross(dpdz, dpdx));
    let ny = max(n.y, 0.05);
    return vec4<f32>(-n.x / ny, -n.z / ny, dpdx.x * dpdz.z - dpdx.z * dpdz.x, lost);
}

// Crest foam coverage from the Jacobian (CPU: `swell::crest_foam`).
fn crest_foam(j: f32, strength: f32, onset: f32) -> f32 {
    return clamp(strength * smoothstep(onset, onset + FOAM_RAMP, 1.0 - j), 0.0, 1.0);
}

// The most the whitecap rescale multiplies the drawn compression by (CPU:
// `ocean_foam::WHITECAP_RESCALE_MAX`).
const WHITECAP_RESCALE_MAX: f32 = 4.0;

// Band `band`'s lingering-foam history at the rest point `l` (ADR-2843): layer `2 bands + band`,
// bilinear and wrapping as `ocean_load` reads the maps (CPU: `FoamHistory::sample`).
fn ocean_history(band: u32, bands: u32, l: vec2<f32>) -> f32 {
    let a = ocean.band[2u * band];
    let uv = fract(a.xy + l * a.z) * a.w;
    let c = floor(uv);
    let f = uv - c;
    let mask = i32(a.w) - 1;
    let i0 = i32(c.x) & mask;
    let j0 = i32(c.y) & mask;
    let i1 = (i0 + 1) & mask;
    let j1 = (j0 + 1) & mask;
    let page = 2 * i32(bands) + i32(band);
    let t00 = textureLoad(ocean_tex, vec2<i32>(i0, j0), page, 0).x;
    let t10 = textureLoad(ocean_tex, vec2<i32>(i1, j0), page, 0).x;
    let t01 = textureLoad(ocean_tex, vec2<i32>(i0, j1), page, 0).x;
    let t11 = textureLoad(ocean_tex, vec2<i32>(i1, j1), page, 0).x;
    let top = t00 + (t10 - t00) * f.x;
    let bottom = t01 + (t11 - t01) * f.x;
    return top + (bottom - top) * f.y;
}

// The ocean's crest foam with the ADR-2843 options on (CPU: `OceanFrame::drawn_foam`): the drawn
// Jacobian `fr.z` rescaled by the deviation the faded bands lost (`fr.w`) when `shore.z` is on,
// and the larger of that and every band's lingering foam, faded on `footprint`, when `header.w`
// is on. The default frame never calls this.
fn ocean_foam_extra(fr: vec4<f32>, l: vec2<f32>, footprint: f32) -> f32 {
    var total = 0.0;
    var lingering = 0.0;
    let bands = u32(ocean.header.x);
    for (var b = 0u; b < 3u; b = b + 1u) {
        if (b >= bands) {
            break;
        }
        let m = ocean.band[2u * b + 1u];
        total = total + m.y;
        let fade = wave_fade(footprint, m.x);
        if (ocean.header.w > 0.5 && fade > 0.0) {
            lingering = max(lingering, fade * ocean_history(b, bands, l));
        }
    }
    var j = fr.z;
    if (ocean.shore.z > 0.5 && total > 0.0) {
        let drawn = max(total - fr.w, 0.0);
        var r = WHITECAP_RESCALE_MAX;
        if (drawn > 0.0) {
            r = min(sqrt(total / drawn), WHITECAP_RESCALE_MAX);
        }
        j = 1.0 - r * (1.0 - j);
    }
    let instant = crest_foam(j, ocean.header.y, ocean.header.z);
    return max(instant, clamp(ocean.header.y * lingering, 0.0, 1.0));
}

// Lace and raft foam (ADR-16498, CPU: `ocean_foam_look`). Off unless `ocean.wind.w` is 1.
// Knots are the measured quantiles of the 3×3 bowl field, shares 0, 1/8, …, 1.
const LACE_TILE: f32 = 6.4;
const LACE_K0: f32 = -0.796099;
const LACE_K1: f32 = -0.470512;
const LACE_K2: f32 = -0.412724;
const LACE_K3: f32 = -0.366160;
const LACE_K4: f32 = -0.325794;
const LACE_K5: f32 = -0.284539;
const LACE_K6: f32 = -0.232313;
const LACE_K7: f32 = -0.158564;
const LACE_K8: f32 = 0.233600;

fn foam_warp(p: vec2<f32>) -> vec2<f32> {
    let a = sin(p.yx * vec2<f32>(0.83, 0.71) + vec2<f32>(1.3, 4.1));
    let b = sin(p.yx * vec2<f32>(0.37, 0.43) + a * 0.8 + vec2<f32>(2.7, 0.4));
    return vec2<f32>(a.x * 0.13 + b.x * 0.34, a.y * 0.15 + b.y * 0.31);
}

fn foam_bowl(p: vec2<f32>, cell: vec2<i32>) -> f32 {
    let h = ocean_hash(cell);
    let h2 = ocean_hash(cell + vec2<i32>(19, 7));
    let j = (h - vec2<f32>(0.5)) * 0.8;
    let r = 0.28 + 0.34 * h2.x;
    let d = p - (vec2<f32>(cell) + vec2<f32>(0.5) + j);
    let s0 = (length(d) - r) / (0.55 + 0.45 * r);
    let shaped = select(s0, s0 * (0.22 + 0.78 * h2.y), s0 < 0.0);
    return exp(-shaped * 2.4);
}

fn foam_lace_raw(xz: vec2<f32>) -> f32 {
    let p = (xz + foam_warp(xz)) / LACE_TILE;
    let cell = vec2<i32>(i32(floor(p.x)), i32(floor(p.y)));
    var acc = 0.0;
    for (var j = -1; j <= 1; j = j + 1) {
        for (var i = -1; i <= 1; i = i + 1) {
            acc = acc + foam_bowl(p, cell + vec2<i32>(i, j));
        }
    }
    return -log(max(acc, 1.0e-12)) / 2.4;
}

fn foam_lace_rank(raw: f32) -> f32 {
    if (raw <= LACE_K0) { return 0.0; }
    if (raw >= LACE_K8) { return 1.0; }
    if (raw <= LACE_K1) { return (raw - LACE_K0) / max(LACE_K1 - LACE_K0, 1.0e-8) / 8.0; }
    if (raw <= LACE_K2) { return (1.0 + (raw - LACE_K1) / max(LACE_K2 - LACE_K1, 1.0e-8)) / 8.0; }
    if (raw <= LACE_K3) { return (2.0 + (raw - LACE_K2) / max(LACE_K3 - LACE_K2, 1.0e-8)) / 8.0; }
    if (raw <= LACE_K4) { return (3.0 + (raw - LACE_K3) / max(LACE_K4 - LACE_K3, 1.0e-8)) / 8.0; }
    if (raw <= LACE_K5) { return (4.0 + (raw - LACE_K4) / max(LACE_K5 - LACE_K4, 1.0e-8)) / 8.0; }
    if (raw <= LACE_K6) { return (5.0 + (raw - LACE_K5) / max(LACE_K6 - LACE_K5, 1.0e-8)) / 8.0; }
    if (raw <= LACE_K7) { return (6.0 + (raw - LACE_K6) / max(LACE_K7 - LACE_K6, 1.0e-8)) / 8.0; }
    return (7.0 + (raw - LACE_K7) / max(LACE_K8 - LACE_K7, 1.0e-8)) / 8.0;
}

fn foam_probit(u: f32) -> f32 {
    let p = clamp(u, 0.0005, 0.9995);
    let q = min(p, 1.0 - p);
    let t = sqrt(-2.0 * log(q));
    let z = t - (2.515517 + 0.802853 * t + 0.010328 * t * t)
        / (1.0 + 1.432788 * t + 0.189269 * t * t + 0.001308 * t * t * t);
    return select(z, -z, p < 0.5);
}

fn foam_profile_mean(d: f32) -> vec2<f32> {
    let dd = max(d, 1.0e-4);
    let k = 1.0 / (1.0 + 0.22 * dd);
    let amount = dd * k;
    let mean = 1.25 * amount - 0.12 + 0.3 * log(dd / (dd + 0.15));
    let spread = 0.28 + 0.32 * amount;
    return vec2<f32>(mean, spread);
}

fn foam_scatter(t: f32) -> f32 {
    let tau = 3.2 * max(t - 0.25, 0.0);
    return min(1.0, 1.2 * tau / (1.0 + tau));
}

fn foam_cap(rho: f32) -> f32 {
    return max(sqrt(max(1.2455 - rho * rho, 0.0)) - 0.496, 0.0) / 0.62;
}

fn foam_raft_rho(xz: vec2<f32>) -> f32 {
    let p = xz / 0.78;
    let cell = vec2<i32>(i32(floor(p.x)), i32(floor(p.y)));
    let h = ocean_hash(cell + vec2<i32>(5209, 3));
    let h2 = ocean_hash(cell + vec2<i32>(8, 8));
    let ctr = vec2<f32>(cell) + vec2<f32>(0.5) + (h - vec2<f32>(0.5)) * 0.9;
    let r = 0.35 + 0.25 * h2.x;
    return length(p - ctr) / max(r, 1.0e-3);
}

fn foam_look_cover(density: f32, xz: vec2<f32>) -> f32 {
    let d = clamp(density, 0.0, 2.0);
    if (!(d > 0.0)) {
        return 0.0;
    }
    let g = foam_probit(foam_lace_rank(foam_lace_raw(xz)));
    let ms = foam_profile_mean(d);
    let t = ms.x - ms.y * g;
    if (!(t > 0.0)) {
        return 0.0;
    }
    let raft_patch = ocean_hash(vec2<i32>(i32(floor(xz.x * 0.17)), i32(floor(xz.y * 0.17)))).x;
    let alive = smoothstep(0.0, 0.5, t) * mix(1.0, mix(0.45, 1.0, raft_patch), smoothstep(0.55, 1.15, t));
    let raft = alive * foam_cap(min(foam_raft_rho(xz), 1.0));
    let white = foam_scatter(t) * smoothstep(0.25, 0.95, t);
    return clamp(white * (1.0 - 0.35 * raft) + raft * foam_scatter(t), 0.0, 1.0);
}

// Shift of the ring boundary `j` (the boundary at the inner half size times 2^j).
fn ring_node(j: u32) -> vec2<f32> {
    let v = swell.shifts[j / 2u];
    return select(v.xy, v.zw, (j % 2u) == 1u);
}

// How far the per-ring snap moves the ring-grid vertex at `local` (CPU: `RingGrid::ring_shift`):
// zero inside the inner square, then linear in the Chebyshev distance between the shifts of the
// ring's two boundaries. The ring count is not in the uniform: a boundary past the last ring holds
// zero shifts, so the loop's end is the grid's edge.
fn ring_shift(local: vec2<f32>) -> vec2<f32> {
    let rho = max(abs(local.x), abs(local.y));
    let inner = swell.grid.w;
    if (rho <= inner) {
        return vec2<f32>(0.0);
    }
    var upper = inner;
    var k = 1u;
    for (var i = 1u; i < 19u; i = i + 1u) {
        if (rho > upper * 2.0) {
            upper = upper * 2.0;
            k = k + 1u;
        }
    }
    let t = clamp((rho - upper) / upper, 0.0, 1.0);
    return ring_node(k - 1u) * (1.0 - t) + ring_node(k) * t;
}

// The rest point (meters from the grid center) of the ring-grid vertex at `local`: the grid
// center plus the offset, clamped to body `b`'s rest rectangle.
fn ring_rest(b: u32, local: vec2<f32>) -> vec2<f32> {
    let o = swell.grid.xy;
    let r = swell.b[b].rect;
    return clamp(o + local, r.xy - r.zw, r.xy + r.zw) - o;
}

// World position of the ring-grid vertex at `local` for swell body `b` (CPU: `gpu::ring_vertex`).
// The world displacement field at world `xz` (ADR-16462): `(h, dh/dx, dh/dz)` summed over the
// drawn waves in list order, the same function the terrain draws with. Water draws no motion
// vectors, so only the current tick is read.
fn world_field(xz: vec2<f32>) -> vec3<f32> {
    var acc = vec3<f32>(0.0);
    let count = min(frame.world_head.x, 32u);
    for (var i = 0u; i < count; i = i + 1u) {
        let r0 = frame.world_waves[2u * i];
        let r1 = frame.world_waves[2u * i + 1u];
        acc = acc + world_wave_term(xz, r0.xy, r0.z, r0.w, r1.x);
    }
    return acc;
}

// The field's height at world `xz`, 0 at rest without a loop.
fn world_lift(xz: vec2<f32>) -> f32 {
    if (frame.world_head.x == 0u) {
        return 0.0;
    }
    return world_field(xz).x;
}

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

// Height, slope and foam at the displaced coordinates, as in WakeField::sample.
fn wake_at(b: u32, xz: vec2<f32>) -> vec4<f32> {
    var sum = vec4<f32>(0.0);
    let count = min(256u, u32(shore.flags.y));
    if (count == 0u || (u32(shore.flags.z) & (1u << b)) != 0u) {
        return sum;
    }
    for (var i = 0u; i < count; i += 1u) {
        let a = shore.wakes[2u * i];
        let d = shore.wakes[2u * i + 1u];
        let delta = xz - a.xy;
        let r = length(delta);
        let envelope = a.z / sqrt(1.0 + r);
        let phase = a.w * (r - d.z);
        let height = envelope * cos(phase);
        let dir = select(d.xy, delta / max(r, 1.0e-4), r > 1.0e-4);
        let dh = -height / (2.0 * (1.0 + r)) - envelope * a.w * sin(phase);
        sum += vec4<f32>(height, dh * dir, clamp(envelope * a.w * d.w, 0.0, 1.0));
    }
    return vec4<f32>(sum.xyz, min(sum.w, 1.0));
}

// Displaced world position and the rise that determines the moving waterline.
fn wave_world(b: u32, l: vec2<f32>, cell: f32) -> vec4<f32> {
    let o = swell.grid.xy;
    let bed = shore_at(shore_field(b), o + l, shore.flags.x > 0.5);
    let w = ocean_weight(b, bed.sample.x);
    var d = vec3<f32>(0.0);
    if (w < 1.0) {
        d = (1.0 - w) * swell_at(b, l, cell, bed).offset;
    }
    if (w > 0.0) {
        d = d + w * ocean_offset(l, cell);
    }
    let xz = select(vec2<f32>(o.x + l.x + d.x, o.y + l.y + d.z), o + l, swell.b[b].level.y > 1.5);
    return vec4<f32>(xz.x, swell.b[b].level.x + d.y + world_lift(xz) + wake_at(b, xz).x, xz.y, d.y);
}

fn ring_world(b: u32, local: vec2<f32>) -> vec3<f32> {
    if (swell.b[b].level.y > 1.5) {
        return wave_world(b, local, 0.0).xyz;
    }
    return wave_world(b, ring_rest(b, local + ring_shift(local)), ring_cell(local)).xyz;
}

@vertex
fn vs_main(v: VsIn) -> VsOut {
    let b = min(v.body, 15u);
    if (swell.b[b].level.y > 0.5) {
        // Lake vertices already hold world positions. The grid stores local offsets.
        let lake = swell.b[b].level.y > 1.5;
        let local = select(v.position.xz, v.position.xz - swell.grid.xy, lake);
        let l = select(ring_rest(b, local + ring_shift(local)), local, lake);
        let world = wave_world(b, l, select(ring_cell(local), 0.0, lake));
        let rest = swell.grid.xy + l;
        return VsOut(
            frame.view_proj * vec4<f32>(world.xyz, 1.0),
            world.xyz,
            v.body,
            v.flow,
            v.right,
            0.0,
            v.half_width,
            vec2<f32>(-rest.y, rest.x),
            l,
            world.w,
            0.0,
        );
    }
    // Planes and ribbons rise with the world displacement (ADR-16462); the rest level is the body's.
    let p = vec3<f32>(v.position.x, v.position.y + world_lift(v.position.xz) + wake_at(b, v.position.xz).x, v.position.z);
    // Built by value: a struct-typed function local breaks SPIR-V 1.6 (ADR-026).
    return VsOut(
        frame.view_proj * vec4<f32>(p, 1.0),
        p,
        v.body,
        v.flow,
        v.right,
        v.lateral,
        v.half_width,
        v.ripple,
        vec2<f32>(v.position.y, 0.0),
        0.0,
        v.grade,
    );
}

fn linear_depth(d: f32) -> f32 {
    let n = frame.depth.x;
    let f = frame.depth.y;
    return n * f / max(f - d * (f - n), 1.0e-6);
}

fn world_at(uv: vec2<f32>, d: f32) -> vec3<f32> {
    let ndc = vec4<f32>(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, d, 1.0);
    let w = frame.inv_view_proj * ndc;
    return w.xyz / w.w;
}

// Screen uv (xy) and NDC depth (z) of a world point; w = 0 behind the eye.
fn project(p: vec3<f32>) -> vec4<f32> {
    let c = frame.view_proj * vec4<f32>(p, 1.0);
    if (c.w <= 1.0e-5) {
        return vec4<f32>(0.0);
    }
    let ndc = c.xyz / c.w;
    return vec4<f32>(ndc.x * 0.5 + 0.5, 0.5 - ndc.y * 0.5, ndc.z, 1.0);
}

fn on_screen(uv: vec2<f32>) -> bool {
    return all(uv >= vec2<f32>(0.0)) && all(uv <= vec2<f32>(1.0));
}

fn texel_of(uv: vec2<f32>) -> vec2<i32> {
    let size = vec2<i32>(frame.screen.xy);
    return clamp(vec2<i32>(uv * frame.screen.xy), vec2<i32>(0), size - vec2<i32>(1));
}

fn fresnel(cos_theta: f32, f0: f32) -> f32 {
    let m = 1.0 - clamp(cos_theta, 0.0, 1.0);
    let m2 = m * m;
    return f0 + (1.0 - f0) * m2 * m2 * m;
}

// Analytic sky: horizon to zenith by elevation.
fn sky(dir: vec3<f32>) -> vec3<f32> {
    let t = pow(clamp(dir.y, 0.0, 1.0), 0.45);
    return mix(frame.sky_horizon.rgb, frame.sky_zenith.rgb, t);
}

// Height of the standing-wave field of one obstacle at offset `d` from its center.
fn standing(d: vec2<f32>, radius: f32, fdir: vec2<f32>, k: f32, lambda: f32) -> f32 {
    let side = vec2<f32>(-fdir.y, fdir.x);
    let u = dot(d, fdir);
    let w = dot(d, side);
    let r = length(d);
    let rr = max(r - radius, 0.0);
    let up = clamp(-u / max(r, 1.0e-4), 0.0, 1.0);
    // Pile-up rings, strongest upstream.
    let bow = cos(k * rr) * exp(-rr / (radius + 0.6 * lambda)) * (0.3 + 0.7 * up);
    // Kelvin wake arms downstream.
    let down = max(u, 0.0);
    let arm = abs(w) - (radius + down * KELVIN_TAN);
    let spread = 0.02 + 0.015 * down + 0.1 * radius * radius;
    let wake = cos(k * down) * exp(-arm * arm / spread) * exp(-down / (6.0 * lambda + 4.0 * radius))
        * smoothstep(0.0, radius + 0.1, u);
    return bow + 0.8 * wake;
}

// Whitewater around one obstacle, 0..1.
fn whitewater(d: vec2<f32>, radius: f32, fdir: vec2<f32>) -> f32 {
    let side = vec2<f32>(-fdir.y, fdir.x);
    let u = dot(d, fdir);
    let w = dot(d, side);
    let r = length(d);
    let rr = max(r - radius, 0.0);
    let up = clamp(-u / max(r, 1.0e-4), 0.0, 1.0);
    let cushion = (1.0 - smoothstep(0.0, 0.08 + 0.2 * radius, rr)) * (0.25 + 0.75 * up);
    let down = max(u, 0.0);
    let arm = abs(w) - (radius + down * KELVIN_TAN);
    let trail = exp(-arm * arm / 0.004) * exp(-down / (1.2 * radius + 0.3)) * step(0.0, u);
    return clamp(cushion + 0.5 * trail, 0.0, 1.0);
}

struct Ripple {
    slope: vec2<f32>,
    variance: f32,
    height: f32,
}

fn decode_ripple(t: vec4<f32>) -> Ripple {
    let slope = (t.rg * 2.0 - 1.0) * SLOPE_RANGE;
    return Ripple(slope, max(t.b * SLOPE_SQ_RANGE - dot(slope, slope), 0.0), t.a);
}

struct Hit {
    uv: vec2<f32>,
    weight: f32,
}

// Screen-space reflection: an exponential march along `dir` from `origin` against the scene depth,
// then a bisection between the last two steps. Explicit loads only (FXC-safe loops).
fn trace_reflection(origin: vec3<f32>, dir: vec3<f32>, dist: f32, march: f32) -> Hit {
    let miss = Hit(vec2<f32>(0.0), 0.0);
    let steps = u32(march);
    if (steps == 0u) {
        return miss;
    }
    var t = 0.03 + 0.004 * dist;
    let t_max = clamp(dist * 3.0 + 20.0, 20.0, 600.0);
    let growth = pow(t_max / t, 1.0 / f32(steps));
    var prev = t;
    for (var i = 0u; i < 64u; i = i + 1u) {
        if (i >= steps) {
            break;
        }
        prev = t;
        t = t * growth;
        let q = project(origin + dir * t);
        if (q.w == 0.0 || !on_screen(q.xy) || q.z > 1.0) {
            break;
        }
        let sd = textureLoad(depth_tex, texel_of(q.xy), 0);
        if (sd >= 1.0) {
            continue;
        }
        let lr = linear_depth(q.z);
        let ls = linear_depth(sd);
        let thickness = max(0.25, (t - prev) * 1.5) + 0.02 * ls;
        if (lr > ls && lr - ls < thickness) {
            var a = prev;
            var b = t;
            // One bisection step per eight march steps (High 3, Ultra 6).
            let refine = steps / 8u;
            for (var j = 0u; j < 8u; j = j + 1u) {
                if (j >= refine) {
                    break;
                }
                let m = 0.5 * (a + b);
                let qm = project(origin + dir * m);
                let sm = textureLoad(depth_tex, texel_of(qm.xy), 0);
                if (qm.w != 0.0 && sm < 1.0 && linear_depth(qm.z) > linear_depth(sm)) {
                    b = m;
                } else {
                    a = m;
                }
            }
            let qh = project(origin + dir * b);
            let edge = min(min(qh.x, 1.0 - qh.x), min(qh.y, 1.0 - qh.y));
            return Hit(qh.xy, smoothstep(0.0, 0.06, edge) * (1.0 - smoothstep(0.7, 1.0, t / t_max)));
        }
    }
    return miss;
}

// The sky seen in the frame itself in direction `dir`, when that direction is on screen and the
// frame shows sky there. Returns the uv and 1, or 0.
fn sky_on_screen(dir: vec3<f32>) -> Hit {
    let miss = Hit(vec2<f32>(0.0), 0.0);
    let q = project(frame.eye.xyz + dir * (frame.depth.y * 0.5));
    if (q.w == 0.0 || !on_screen(q.xy)) {
        return miss;
    }
    let sd = textureLoad(depth_tex, texel_of(q.xy), 0);
    if (sd < 1.0) {
        return miss;
    }
    let edge = min(min(q.x, 1.0 - q.x), min(q.y, 1.0 - q.y));
    return Hit(q.xy, smoothstep(0.0, 0.05, edge));
}

// Screen-space sun visibility: march toward the sun against the scene depth (bank and rock
// shadows on the water). 1 = lit.
fn sun_visibility(origin: vec3<f32>, to_sun: vec3<f32>, march: f32) -> f32 {
    let steps = u32(march);
    if (steps == 0u || frame.sun_dir.w <= 0.0) {
        return 1.0;
    }
    var t = 0.08;
    let growth = pow(30.0 / t, 1.0 / f32(steps));
    for (var i = 0u; i < 32u; i = i + 1u) {
        if (i >= steps) {
            break;
        }
        t = t * growth;
        let q = project(origin + to_sun * t);
        if (q.w == 0.0 || !on_screen(q.xy)) {
            break;
        }
        let sd = textureLoad(depth_tex, texel_of(q.xy), 0);
        if (sd >= 1.0) {
            continue;
        }
        let lr = linear_depth(q.z);
        let ls = linear_depth(sd);
        if (lr > ls + 0.05 && lr - ls < 3.0 + 0.05 * t) {
            return 0.0;
        }
    }
    return 1.0;
}

// ---- Extra directional lights and their shadows (ADR-10495) ----
//
// The frame's shadow tile list and shadow atlas (`TranslucentLayer::bind_light_shadows`): a tile is
// the frame's `ShadowTile` (world to the tile's clip space, the atlas rect as scale xy + offset zw,
// the receiver bias: x world size of a texel, y depth per world unit, w the cascade's view range).
// The CPU mirror is `receive.rs` (`extra_light_visibility`); a device without fragment storage
// buffers gets the source without the list (its length 0, a tile read a zero tile; `receive.rs`
// `shader_source`), so every light there is unshadowed.
struct WaterShadowTile {
    view_proj: mat4x4<f32>,
    uv: vec4<f32>,
    bias: vec4<f32>,
}

@group(2) @binding(16) var<storage, read> water_recv_tiles: array<WaterShadowTile>;
// The frame's shadow atlas (depth, read as float), or a 1 x 1 stand-in.
@group(2) @binding(17) var water_recv_atlas: texture_2d<f32>;
// The planar reflection drawn for this camera (ADR-14835; `Rgba8UnormSrgb`, tonemapped), or a
// 1 x 1 stand-in no slot samples.
@group(2) @binding(18) var water_planar_tex: texture_2d<f32>;
// Outdoor physical-atmosphere aerial-perspective LUT (ADR-15783; 16 slices x 2 km, Rgba16Float),
// or a 1 x 1 clear-air stand-in.
@group(2) @binding(19) var water_aerial_lut: texture_2d<f32>;
// Outdoor froxel volumetric-fog accumulated atlas (ADR-15783; Rgba16Float), or a 1 x 1 stand-in.
@group(2) @binding(20) var water_froxel_fog: texture_2d<f32>;

const WATER_AERIAL_SLICES: i32 = 16;
const WATER_AERIAL_STEP_KM: f32 = 2.0;

// Procedural sky color mirroring `regia::utils::sky_color` for analytic aerial in-scatter.
fn water_sky_color(dir: vec3<f32>) -> vec3<f32> {
    let t = dir.y;
    let horizon = vec3<f32>(0.78, 0.85, 0.95);
    let zenith = vec3<f32>(0.20, 0.40, 0.92);
    let ground = vec3<f32>(0.34, 0.33, 0.31);
    if (t > 0.0) {
        return mix(horizon, zenith, 1.0 - exp(-t * 3.0));
    }
    return mix(horizon, ground, 1.0 - exp(t * 2.0));
}

// Analytic haze in-scatter mirroring `regia::aerial::haze_inscatter`, in `out_scale` units.
fn water_haze_inscatter(view_dir: vec3<f32>, to_sun: vec3<f32>, sun_irrad: vec3<f32>, sky_scale: f32) -> vec3<f32> {
    var flat_dir = vec3<f32>(view_dir.x, 0.0, view_dir.z);
    if (dot(flat_dir, flat_dir) < 1.0e-6) {
        flat_dir = vec3<f32>(1.0, 0.0, 0.0);
    }
    let horizon = normalize(normalize(flat_dir) + vec3<f32>(0.0, 0.06, 0.0));
    let sky_r = water_sky_color(horizon) * sky_scale;
    let g = 0.6;
    let g2 = g * g;
    let denom = max(1.0 + g2 - 2.0 * g * dot(view_dir, to_sun), 1.0e-4);
    let hg = (1.0 - g2) / (4.0 * PI * denom * sqrt(denom));
    return sky_r + sun_irrad * (0.02 * hg);
}

// Optical depth of exponential height fog integrated along the view segment (`regia::aerial`).
fn water_height_fog_optical(camera: vec3<f32>, world: vec3<f32>, params: vec4<f32>) -> f32 {
    let distance = length(world - camera);
    let k = max(params.y, 0.0);
    let start = params.x * exp(-k * (camera.y - params.z));
    let dh = world.y - camera.y;
    var integral = 1.0;
    if (abs(k * dh) > 1.0e-4) {
        integral = (1.0 - exp(-k * dh)) / (k * dh);
    }
    return max(start * distance * integral, 0.0);
}

// Sky-LUT UV parameterization mirroring `outdoor_sky.wgsl::sky_uv` (Hillaire 2020).
fn water_aerial_sky_uv(view: vec3<f32>, sun: vec3<f32>) -> vec2<f32> {
    let up = vec3<f32>(0.0, 1.0, 0.0);
    let sun_h = sun - up * dot(sun, up);
    let view_h = view - up * dot(view, up);
    let sun_n = select(vec3<f32>(0.0, 0.0, 1.0), normalize(sun_h), length(sun_h) > 1.0e-4);
    let view_n = select(up, normalize(view_h), length(view_h) > 1.0e-4);
    let sin_az = dot(cross(sun_n, view_n), up);
    let cos_az = clamp(dot(sun_n, view_n), -1.0, 1.0);
    let azimuth = atan2(sin_az, cos_az);
    let uu = fract(azimuth / TAU + 0.5);
    let lat = asin(clamp(view.y, -1.0, 1.0));
    let vv = 0.5 + 0.5 * sign(lat) * sqrt(abs(lat) / (0.5 * PI));
    return vec2<f32>(uu, clamp(vv, 0.0, 1.0));
}

fn water_aerial_fetch(x: i32, y: i32, slice: i32, w: i32, h: i32) -> vec4<f32> {
    var xi = x % w;
    if (xi < 0) {
        xi = xi + w;
    }
    let yi = clamp(y, 0, h - 1);
    return textureLoad(water_aerial_lut, vec2<i32>(xi + slice * w, yi), 0);
}

fn water_aerial_texel(uv: vec2<f32>, slice: i32) -> vec4<f32> {
    let dims = vec2<i32>(textureDimensions(water_aerial_lut));
    let w = max(dims.x / WATER_AERIAL_SLICES, 1);
    let h = max(dims.y, 1);
    let fu = fract(uv.x) * f32(w) - 0.5;
    let fv = clamp(uv.y, 0.0, 1.0) * f32(h) - 0.5;
    let x0 = i32(floor(fu));
    let y0 = i32(floor(fv));
    let tx = fu - floor(fu);
    let ty = fv - floor(fv);
    let a = water_aerial_fetch(x0, y0, slice, w, h);
    let b = water_aerial_fetch(x0 + 1, y0, slice, w, h);
    let c = water_aerial_fetch(x0, y0 + 1, slice, w, h);
    let d = water_aerial_fetch(x0 + 1, y0 + 1, slice, w, h);
    return mix(mix(a, b, tx), mix(c, d, tx), ty);
}

fn water_aerial_at(view: vec3<f32>, dist_m: f32) -> vec4<f32> {
    let uv = water_aerial_sky_uv(view, frame.sun_dir.xyz);
    let pos = clamp((dist_m / 1000.0) / WATER_AERIAL_STEP_KM, 0.0, f32(WATER_AERIAL_SLICES));
    if (pos <= 1.0) {
        return mix(vec4<f32>(0.0, 0.0, 0.0, 1.0), water_aerial_texel(uv, 0), pos);
    }
    let f = pos - 1.0;
    let s0 = min(i32(floor(f)), WATER_AERIAL_SLICES - 1);
    let s1 = min(s0 + 1, WATER_AERIAL_SLICES - 1);
    let t = f - f32(s0);
    return mix(water_aerial_texel(uv, s0), water_aerial_texel(uv, s1), t);
}

fn water_froxel_load(x: i32, y: i32, s: i32) -> vec4<f32> {
    let gx = i32(max(frame.fog_froxel_grid.x, 1.0));
    let gy = i32(max(frame.fog_froxel_grid.y, 1.0));
    let xi = clamp(x, 0, gx - 1);
    let yi = clamp(y, 0, gy - 1);
    return textureLoad(water_froxel_fog, vec2<i32>(xi + s * gx, yi), 0);
}

fn water_froxel_at(uv: vec2<f32>, dist: f32) -> vec4<f32> {
    let gx = max(frame.fog_froxel_grid.x, 1.0);
    let gy = max(frame.fog_froxel_grid.y, 1.0);
    let slices = max(frame.fog_froxel_grid.z, 1.0);
    let fx = clamp(uv.x, 0.0, 0.999) * gx - 0.5;
    let fy = clamp(uv.y, 0.0, 0.999) * gy - 0.5;
    let x0 = i32(floor(fx));
    let y0 = i32(floor(fy));
    let tx = fract(fx);
    let ty = fract(fy);
    let near = max(frame.fog_froxel_range.x, 0.05);
    let far = max(frame.fog_froxel_range.y, near + 0.05);
    let slice = clamp(log(clamp(dist, near, far) / near) / log(far / near), 0.0, 1.0);
    let fs = slice * slices - 1.0;
    let clear = vec4<f32>(0.0, 0.0, 0.0, 1.0);
    if (fs < 0.0) {
        let first = mix(
            mix(water_froxel_load(x0, y0, 0), water_froxel_load(x0 + 1, y0, 0), tx),
            mix(water_froxel_load(x0, y0 + 1, 0), water_froxel_load(x0 + 1, y0 + 1, 0), tx),
            ty,
        );
        return mix(clear, first, fs + 1.0);
    }
    let s0 = clamp(i32(floor(fs)), 0, i32(slices) - 1);
    let s1 = min(s0 + 1, i32(slices) - 1);
    let tz = clamp(fs - floor(fs), 0.0, 1.0);
    let near_slice = mix(
        mix(water_froxel_load(x0, y0, s0), water_froxel_load(x0 + 1, y0, s0), tx),
        mix(water_froxel_load(x0, y0 + 1, s0), water_froxel_load(x0 + 1, y0 + 1, s0), tx),
        ty,
    );
    let far_slice = mix(
        mix(water_froxel_load(x0, y0, s1), water_froxel_load(x0 + 1, y0, s1), tx),
        mix(water_froxel_load(x0, y0 + 1, s1), water_froxel_load(x0 + 1, y0 + 1, s1), tx),
        ty,
    );
    return mix(near_slice, far_slice, tz);
}

// Composed distance fog and aerial perspective for an above-water surface point `s` (body space)
// in the exact pass order of the opaque scene: forward fog, outdoor aerial LUT, then outdoor
// froxel fog (ADR-15783). Returns `(L_target.rgb, T)` where `L_target` is in `out_scale` units.
fn water_surface_fog(s: vec3<f32>, eye: vec3<f32>, uv: vec2<f32>, dist_s: f32) -> vec4<f32> {
    var T = 1.0;
    var L = vec3<f32>(0.0);
    let view_dir = (s - eye) / max(dist_s, 1.0e-4);
    let fog_eye = eye - frame.extra_origin.xyz;
    let fog_world = s - frame.extra_origin.xyz;
    if (frame.fog_params.w > 0.5 && frame.fog_params.x > 0.0 && dist_s > 0.0) {
        let is_linear = frame.fog_params.w > 1.5;
        if (frame.fog_color.a > 0.5) {
            var t_fwd = 1.0;
            if (is_linear) {
                t_fwd = 1.0 - clamp((dist_s - frame.fog_params.y) * frame.fog_params.x, 0.0, 1.0);
            } else {
                t_fwd = exp(-water_height_fog_optical(fog_eye, fog_world, frame.fog_params));
            }
            let luma = dot(frame.fog_color.rgb, vec3<f32>(0.2126, 0.7152, 0.0722));
            let tint = frame.fog_color.rgb / max(luma, 1.0e-3);
            let haze = water_haze_inscatter(
                view_dir,
                frame.sun_dir.xyz,
                frame.sun_color.rgb * frame.sun_dir.w,
                frame.fog_misc.y * frame.lava.w,
            ) * tint;
            T = t_fwd;
            L = haze * (1.0 - t_fwd);
        } else {
            var amt = 0.0;
            if (is_linear) {
                amt = clamp((dist_s - frame.fog_params.y) * frame.fog_params.x, 0.0, 1.0);
            } else {
                let height_density = frame.fog_params.x * exp(-frame.fog_params.y * (fog_world.y - frame.fog_params.z));
                amt = 1.0 - exp(-max(dist_s, 0.0) * max(height_density, 0.0));
            }
            let l_flat = frame.fog_color.rgb * (frame.lava.w / max(frame.fog_misc.x, 1.0e-8));
            T = 1.0 - amt;
            L = l_flat * amt;
        }
    }
    if (frame.fog_outdoor.x > 0.5) {
        let air = water_aerial_at(view_dir, dist_s);
        let ta = clamp(air.a, 0.0, 1.0);
        T = T * ta;
        L = L * ta + air.rgb * frame.lava.w;
    }
    if (frame.fog_outdoor.y > 0.5) {
        let acc = water_froxel_at(uv, dist_s);
        let tf = clamp(acc.a, 0.0, 1.0);
        T = T * tf;
        L = L * tf + acc.rgb * frame.lava.w;
    }
    return vec4<f32>(L, T);
}

// The planar reflection at surface point `p` (body space) with reflection normal `n` (ADR-14835,
// ADR-15932): `rgb` radiance x out_scale, `a` its weight (0 outside the mirrored image, fading in
// over the image's outer 4 %). The point is put on the plane, then moved along the plane by the
// normal's tangential part (the ripples' distortion) and projected into the mirrored view. When
// `fade_by_plane_dist` is true (ribbons and non-swell/non-ocean bodies), fragments that drift away
// from the fitted reflection plane smoothly fade out so distant sloped stream reaches do not
// sample a mismatched altitude. The texel was tonemapped into an sRGB target; `v / (1 - v)` scaled
// by `planar_misc.y` takes it back to radiance (exact at mid grey, an approximation of the inverse
// tonemap elsewhere).
fn planar_reflection(p: vec3<f32>, n: vec3<f32>, fade_by_plane_dist: bool) -> vec4<f32> {
    let plane_n = frame.planar_plane.xyz;
    let world = p - frame.extra_origin.xyz;
    let dist_from_plane = dot(plane_n, world) - frame.planar_plane.w;
    let plane_w = select(1.0, 1.0 - smoothstep(0.5, 1.5, abs(dist_from_plane)), fade_by_plane_dist);
    if (plane_w <= 0.0) {
        return vec4<f32>(0.0);
    }
    let on_plane = world - plane_n * dist_from_plane;
    let q = on_plane + (n - plane_n * dot(n, plane_n)) * frame.planar_misc.z;
    let c = frame.planar_clip * vec4<f32>(q, 1.0);
    if (c.w <= 1.0e-5) {
        return vec4<f32>(0.0);
    }
    let ndc = c.xy / c.w;
    let puv = vec2<f32>(ndc.x * 0.5 + 0.5, 0.5 - ndc.y * 0.5);
    let edge = min(min(puv.x, 1.0 - puv.x), min(puv.y, 1.0 - puv.y));
    let w = smoothstep(0.0, 0.04, edge) * plane_w;
    if (w <= 0.0) {
        return vec4<f32>(0.0);
    }
    let texel = textureSampleLevel(water_planar_tex, clamp_samp, puv, 0.0).rgb;
    let radiance = texel / max(vec3<f32>(1.0) - texel, vec3<f32>(1.0 / 16.0)) * frame.planar_misc.y;
    return vec4<f32>(radiance, w);
}

// Visibility (1 lit, 0 shadowed) of the extra light toward `l` at `p` (body space) with tile code
// `code`: when `underwater_dq <= 0.0`, the 3 x 3 PCF receiver compare (ADR-10495); when
// `underwater_dq > 0.0`, tests whether a submerged caster lies strictly between `p` and where the
// straight ray along `l` crosses the surface `underwater_dq` meters above (ADR-15783).
fn water_extra_light_sample(code: f32, p: vec3<f32>, normal: vec3<f32>, l: vec3<f32>, underwater_dq: f32) -> f32 {
    let c = u32(max(code, 0.0) + 0.5);
    if (c == 0u || (c & 255u) == 0u) {
        return 1.0;
    }
    let first = (c & 255u) - 1u;
    let count = min((c >> 8u) + 1u, 4u);
    let tiles = arrayLength(&water_recv_tiles);
    let dims = vec2<i32>(textureDimensions(water_recv_atlas, 0));
    let atlas = vec2<f32>(dims);
    let world = p - frame.extra_origin.xyz;
    let view_z = length(p - frame.eye.xyz);
    let no_l = clamp(dot(normal, l), 0.0, 1.0);
    let sin_t = sqrt(max(1.0 - no_l * no_l, 0.0));
    let tan_t = min(sin_t / max(no_l, 1.0e-3), 4.0);
    for (var k = 0u; k < count; k = k + 1u) {
        if (first + k >= tiles) {
            break;
        }
        let bias = water_recv_tiles[first + k].bias;
        let rect = water_recv_tiles[first + k].uv;
        let range = bias.w;
        if (range > 0.0 && view_z > range) {
            continue;
        }
        let texel_world = max(bias.x, 1.0e-6);
        let depth_scale = max(bias.y, 1.0e-9);
        let vp = water_recv_tiles[first + k].view_proj;
        let sample_w = select(world + normal * (1.5 * texel_world * sin_t), world, underwater_dq > 0.0);
        let clip = vp * vec4<f32>(sample_w, 1.0);
        if (clip.w <= 0.0) {
            continue;
        }
        let ndc = clip.xyz / clip.w;
        let local = vec3<f32>(ndc.x * 0.5 + 0.5, 0.5 - ndc.y * 0.5, ndc.z);
        if (any(local.xy < vec2<f32>(0.0)) || any(local.xy > vec2<f32>(1.0)) || local.z > 1.0) {
            continue;
        }
        let lo = rect.zw * atlas;
        let size = rect.xy * atlas;
        let t_min = clamp(vec2<i32>(floor(lo)), vec2<i32>(0), dims - vec2<i32>(1));
        let t_max = clamp(vec2<i32>(ceil(lo + size)) - vec2<i32>(1), t_min, dims - vec2<i32>(1));
        let centre = vec2<i32>(floor(lo + local.xy * size));
        if (underwater_dq > 0.0) {
            let t = clamp(centre, t_min, t_max);
            let stored = textureLoad(water_recv_atlas, t, 0).r;
            let c_world = world + l * (underwater_dq / max(l.y, 1.0e-3));
            let cc = vp * vec4<f32>(c_world, 1.0);
            let crossing = cc.z / max(cc.w, 1.0e-5);
            let bias_z = 2.0 * texel_world * depth_scale;
            if (local.z > stored + bias_z && stored > crossing + bias_z) {
                return 0.0;
            }
            return 1.0;
        }
        let compare_z = local.z - (2.0 + 2.0 * tan_t) * texel_world * depth_scale;
        var lit = 0.0;
        for (var dy = -1; dy <= 1; dy = dy + 1) {
            for (var dx = -1; dx <= 1; dx = dx + 1) {
                let t = clamp(centre + vec2<i32>(dx, dy), t_min, t_max);
                let stored = textureLoad(water_recv_atlas, t, 0).r;
                lit = lit + select(0.0, 1.0, compare_z <= stored);
            }
        }
        let vis = lit / 9.0;
        if (k + 1u == count && range > 0.0) {
            return mix(vis, 1.0, smoothstep(0.9 * range, range, view_z));
        }
        return vis;
    }
    return 1.0;
}

fn water_extra_light_vis(code: f32, p: vec3<f32>, normal: vec3<f32>, l: vec3<f32>) -> f32 {
    return water_extra_light_sample(code, p, normal, l, 0.0);
}

// Whether extra directional light `l` reaches underwater point `q` (`dq` meters below the surface)
// through both above-surface casters at the refracted surface crossing and underwater casters
// between `q` and the surface (ADR-15783, mirror of `shaft_sun_visibility`).
fn shaft_extra_light_vis(code: f32, q: vec3<f32>, dq: f32, beam: vec3<f32>, l: vec3<f32>) -> f32 {
    let s = q + beam * (dq / min(beam.y, -1.0e-3));
    let up = vec3<f32>(0.0, 1.0, 0.0);
    let above = water_extra_light_vis(code, s, up, l);
    if (above <= 0.0) {
        return 0.0;
    }
    return above * water_extra_light_sample(code, q, up, l, dq);
}

// What the extra lights add at a water point: `glint` the GGX reflection (as the sun's glint, with
// the body's glint scale) and `light_in` the light entering the water (as the sun's `light_in`:
// irradiance on the level surface / pi), each shadowed by `water_extra_light_vis`.
struct WaterExtraLight {
    glint: vec3<f32>,
    light_in: vec3<f32>,
}

fn water_extra_lights(s: vec3<f32>, n: vec3<f32>, v: vec3<f32>, cos_v: f32, a2: f32, glint_scale: f32) -> WaterExtraLight {
    var glint = vec3<f32>(0.0);
    var light_in = vec3<f32>(0.0);
    if (frame.extra_origin.w < 0.5) {
        return WaterExtraLight(glint, light_in);
    }
    let up = vec3<f32>(0.0, 1.0, 0.0);
    for (var i = 0u; i < 3u; i = i + 1u) {
        let row = frame.extra_dir[2u * i];
        if (row.w < 0.5) {
            continue;
        }
        let l = -normalize(row.xyz);
        if (l.y <= 0.0) {
            continue;
        }
        let colour = frame.extra_dir[2u * i + 1u];
        let vis = water_extra_light_vis(colour.w, s + vec3<f32>(0.0, 0.02, 0.0), up, l);
        if (vis <= 0.0) {
            continue;
        }
        light_in = light_in + colour.rgb * (l.y * vis / PI);
        let hv = normalize(l + v);
        let n_l = max(dot(n, l), 0.0);
        if (n_l > 0.0) {
            let n_h = max(dot(n, hv), 0.0);
            let dd = n_h * n_h * (a2 - 1.0) + 1.0;
            let ggx = a2 / (PI * dd * dd);
            let g1v = 2.0 * cos_v / (cos_v + sqrt(a2 + (1.0 - a2) * cos_v * cos_v));
            let g1l = 2.0 * n_l / (n_l + sqrt(a2 + (1.0 - a2) * n_l * n_l));
            let spec = ggx * g1v * g1l * fresnel(max(dot(hv, v), 0.0), WATER_F0) / (4.0 * cos_v);
            glint = glint + colour.rgb * (spec * vis * glint_scale);
        }
    }
    return WaterExtraLight(glint, light_in);
}

// Sunlight focused by the ripples on the bed: the half-height contours of the advected ripple map
// (two flow-map layers) drawn as thin bright lines, strongest at a few decimeters of depth and none
// on calm water (`sun` carries the ripple strength), faded
// out where the map's mips would blur the lines into a uniform glow. Energy is roughly kept (the
// lines brighten what the mean darkens).
fn caustic_gain(bed_xz: vec2<f32>, flow: vec2<f32>, tile: f32, dist: f32, depth: f32, to_sun: vec3<f32>, sun_vis: f32, sun_e: f32, amb_e: f32) -> f32 {
    let ctile = tile * 0.8;
    let footprint = dist * 2.0 * frame.depth.z * frame.screen.w;
    let lod = log2(max(footprint / (ctile / 256.0), 1.0));
    let fade = (1.0 - smoothstep(1.0, 3.0, lod)) * smoothstep(0.02, 0.15, depth) * (1.0 - smoothstep(1.5, 4.0, depth));
    let sun = sun_vis * clamp(to_sun.y * 2.0, 0.0, 1.0) * sun_e / max(sun_e + amb_e, 1.0e-4);
    if (fade * sun <= 0.0) {
        return 1.0;
    }
    let cuv = bed_xz / ctile;
    let ha = textureSampleLevel(ripple_tex, ripple_samp, cuv - flow * (frame.flow.x * frame.flow.w) / ctile + frame.scroll.xy, lod).a;
    let hb = textureSampleLevel(ripple_tex, ripple_samp, cuv - flow * (frame.flow.y * frame.flow.w) / ctile + frame.scroll.zw + vec2<f32>(0.37, 0.61), lod).a;
    let h = mix(hb, ha, frame.flow.z);
    let line = pow(max(1.0 - abs(2.0 * h - 1.0), 0.0), 16.0);
    return max(1.0 + 0.75 * (line - 0.08) * fade * sun, 0.0);
}

// ---- Caustics and underwater sun shafts (ADR-2432) ----
//
// The tile pass `cs_caustic_tile` turns the ripple map into, per texel, the Jacobian terms of the
// sun's refraction map: (tr J, det J, r - r0). A receiver at depth d below the surface is lit
// 1 / |1 + d tr + d^2 det| times the flat surface's light: the inverse area of the refracted
// beam's footprint (flux through the surface is conserved). The CPU mirror and the reference
// (a count of refracted rays) are `caustics.rs`.

// Sampled by the fragment stage and the shaft pass; filled by the tile pass.
@group(1) @binding(0) var caustic_tile: texture_2d<f32>;
// Half-resolution shaft radiance, read by the underwater fog.
@group(1) @binding(1) var shaft_tex: texture_2d<f32>;

struct TileParams {
    // xyz toward the sun, w 1 when the sun is above the horizon
    sun: vec4<f32>,
    // scroll of layer a (xy) and b (zw), in tiles
    scroll: vec4<f32>,
}

@group(2) @binding(0) var<uniform> tile_params: TileParams;
@group(2) @binding(1) var tile_out: texture_storage_2d<rgba16float, write>;
@group(2) @binding(2) var ripple_c: texture_2d<f32>;
@group(2) @binding(3) var shaft_out: texture_storage_2d<rgba16float, write>;

// The shaft passes' parameters (ADR-3251), shared by the march, the resolve and the draw.
struct ShaftParams {
    // World to the sun shadow map's clip space (an orthographic cascade).
    light_vp: mat4x4<f32>,
    // The previous frame's view-projection, for the resolve's reprojection.
    prev_view_proj: mat4x4<f32>,
    // x 1 = a sun shadow map is bound, y depth bias, z 1 = fade the shadow out at the map's edge
    shadow: vec4<f32>,
    // x per-frame jitter offset (0: the fixed pattern), y 1 = the eye is above the surface,
    // z the surface level seen from above, w that body's slot
    march: vec4<f32>,
    // x 1 = the history is valid, y the most frames it averages
    history: vec4<f32>,
}

@group(2) @binding(4) var<uniform> shaft: ShaftParams;
// The frame's sun shadow (a cascade's depth, read as float), or a 1 x 1 stand-in at the far plane.
@group(2) @binding(5) var sun_shadow: texture_2d<f32>;
// The resolve: this frame's raw march, the accumulated history and the new accumulation.
@group(2) @binding(6) var shaft_raw: texture_2d<f32>;
@group(2) @binding(7) var shaft_hist: texture_2d<f32>;
@group(2) @binding(8) var shaft_hist_out: texture_storage_2d<rgba16float, write>;
// The draw's copy of the parameters (it reads `march` for the view from above).
@group(1) @binding(2) var<uniform> shaft_draw: ShaftParams;
// Per-slot caustic tiles for the extra directional lights (ADR-15783; 3 layers).
@group(1) @binding(3) var extra_caustic_tiles: texture_2d_array<f32>;

const CAUSTIC_TILE: f32 = 256.0;
const CAUSTIC_MAX_DENSITY: f32 = 8.0;
const CAUSTIC_LAYER_WEIGHT: f32 = 0.70710678;
const CAUSTIC_CHROMA: f32 = 0.15;

// One ripple texel's slope, wrapped (the CPU `sample_slope`'s `at`).
fn ripple_slope_texel(i: vec2<i32>, size: vec2<i32>) -> vec2<f32> {
    let t = textureLoad(ripple_c, ((i % size) + size) % size, 0).rg;
    return (t * 2.0 - vec2<f32>(1.0)) * SLOPE_RANGE;
}

// The ripple map's slope at uv, bilinear with f32 weights (the CPU `sample_slope`). Filtered by
// hand, not by the sampler: the tile differentiates the slope over two texels (x64 per tile), and
// a sampler that filters 8-bit texels at 8-bit precision (software rasterizers, many mobile GPUs)
// turns its rounding into noise of a few tenths in the Jacobian.
fn ripple_slope(uv: vec2<f32>) -> vec2<f32> {
    let size = vec2<i32>(textureDimensions(ripple_c, 0));
    let f = uv * vec2<f32>(size) - vec2<f32>(0.5);
    let cell = floor(f);
    let t = f - cell;
    let i = vec2<i32>(cell);
    let a = ripple_slope_texel(i, size);
    let b = ripple_slope_texel(i + vec2<i32>(1, 0), size);
    let c = ripple_slope_texel(i + vec2<i32>(0, 1), size);
    let d = ripple_slope_texel(i + vec2<i32>(1, 1), size);
    let top = a + (b - a) * t.x;
    let bottom = c + (d - c) * t.x;
    return top + (bottom - top) * t.y;
}

// The tile's two-layer slope at tile coordinates uv (the CPU `tile_slope`).
fn tile_slope(uv: vec2<f32>) -> vec2<f32> {
    let a = ripple_slope(uv + tile_params.scroll.xy);
    let b = ripple_slope(uv + tile_params.scroll.zw + vec2<f32>(0.37, 0.61));
    return CAUSTIC_LAYER_WEIGHT * (a + b);
}

// Horizontal displacement per metre of depth of the sun's ray refracted at a surface of this slope.
fn sun_displacement(slope: vec2<f32>, to_sun: vec3<f32>) -> vec2<f32> {
    let n = normalize(vec3<f32>(-slope.x, 1.0, -slope.y));
    let t = refract(-to_sun, n, 1.0 / WATER_IOR);
    return t.xz / max(-t.y, 0.05);
}

@compute @workgroup_size(8, 8, 1)
fn cs_caustic_tile(@builtin(global_invocation_id) id: vec3<u32>) {
    if (id.x >= 256u || id.y >= 256u) {
        return;
    }
    let sun = tile_params.sun.xyz;
    let uv = (vec2<f32>(id.xy) + vec2<f32>(0.5)) / CAUSTIC_TILE;
    let h = 2.0 / CAUSTIC_TILE;
    let r0 = sun_displacement(vec2<f32>(0.0), sun);
    let here = sun_displacement(tile_slope(uv), sun);
    let xp = sun_displacement(tile_slope(uv + vec2<f32>(h, 0.0)), sun);
    let xm = sun_displacement(tile_slope(uv - vec2<f32>(h, 0.0)), sun);
    let zp = sun_displacement(tile_slope(uv + vec2<f32>(0.0, h)), sun);
    let zm = sun_displacement(tile_slope(uv - vec2<f32>(0.0, h)), sun);
    let k = 0.5 / h;
    let jxx = (xp.x - xm.x) * k;
    let jzx = (xp.y - xm.y) * k;
    let jxz = (zp.x - zm.x) * k;
    let jzz = (zp.y - zm.y) * k;
    textureStore(tile_out, vec2<i32>(id.xy), vec4<f32>(jxx + jzz, jxx * jzz - jxz * jzx, here - r0));
}

// Relative irradiance at depth d (m) for a body's pattern scale and ripple strength: one
// fixed-point step finds the surface point whose ray lands on xz.
fn caustic_density_at(xz: vec2<f32>, d: f32, ctile: f32, ns: f32, r0: vec2<f32>, shift: vec2<f32>) -> f32 {
    let uv0 = (xz - d * r0) / ctile + shift;
    let c0 = textureSampleLevel(caustic_tile, ripple_samp, uv0, 0.0);
    let uv = uv0 - d * ns * c0.zw / ctile;
    let c = textureSampleLevel(caustic_tile, ripple_samp, uv, 0.0);
    let a = d * ns / ctile;
    let m = 1.0 + a * c.x + a * a * c.y;
    let floor_ = 1.0 / CAUSTIC_MAX_DENSITY;
    return sqrt(1.0 + floor_ * floor_) / sqrt(m * m + floor_ * floor_);
}

fn caustic_depth_fade(depth: f32, sigma: f32, sun_y: f32) -> f32 {
    return smoothstep(0.02, 0.15, depth)
        * exp(-max(sigma, 0.0) * depth / max(sun_y, 0.25))
        * (1.0 - smoothstep(2.0, 6.0, depth));
}

// The gain on the sun's light at a receiver p below the surface at height surface_y, per colour
// channel (the channels focus at slightly different depths when the body asks for dispersion).
// `weight` is the sun's share of the light at p (shadow and sun height included), `shift` the
// flow's advection of the pattern in tiles.
fn caustic_receiver(p: vec3<f32>, surface_y: f32, shift: vec2<f32>, body: Body, slot: u32, dist: f32, weight: f32) -> vec3<f32> {
    let depth = surface_y - p.y;
    let ctile = max(body.surface.y, 0.1) * max(body.caustic.y, 0.1);
    let to_sun = frame.sun_dir.xyz;
    let footprint = dist * 2.0 * frame.depth.z * frame.screen.w;
    let lod = log2(max(footprint / (ctile / CAUSTIC_TILE), 1.0));
    let sigma = body.absorption.g + body.absorption.w;
    var fade = caustic_depth_fade(depth, sigma, to_sun.y) * (1.0 - smoothstep(1.5, 3.5, lod)) * weight;
    // Masked by the shore depth field where the body has one: no caustics on the dry edge.
    let field = shore_field(slot);
    if (field >= 0) {
        let sd = shore_sample(field, p.xz);
        if (sd.x < SHORE_DEEP * 0.5) {
            fade = fade * smoothstep(0.02, 0.15, sd.x);
        }
    }
    if (fade <= 0.0 || body.caustic.x <= 0.0) {
        return vec3<f32>(1.0);
    }
    let ns = body.surface.x;
    let r0 = sun_displacement(vec2<f32>(0.0), to_sun);
    let amount = clamp(body.caustic.x * fade, 0.0, 4.0);
    let spread = body.caustic.z * CAUSTIC_CHROMA;
    let dr = caustic_density_at(p.xz, depth * (1.0 - spread), ctile, ns, r0, shift);
    let dg = caustic_density_at(p.xz, depth, ctile, ns, r0, shift);
    let db = caustic_density_at(p.xz, depth * (1.0 + spread), ctile, ns, r0, shift);
    return vec3<f32>(1.0) + (vec3<f32>(dr, dg, db) - vec3<f32>(1.0)) * amount;
}

// Relative caustic irradiance from extra directional light `slot` (ADR-15783).
fn caustic_density_extra(slot: i32, xz: vec2<f32>, d: f32, ctile: f32, ns: f32, r0: vec2<f32>, shift: vec2<f32>) -> f32 {
    let uv0 = (xz - d * r0) / ctile + shift;
    let c0 = textureSampleLevel(extra_caustic_tiles, ripple_samp, uv0, slot, 0.0);
    let uv = uv0 - d * ns * c0.zw / ctile;
    let c = textureSampleLevel(extra_caustic_tiles, ripple_samp, uv, slot, 0.0);
    let a = d * ns / ctile;
    let m = 1.0 + a * c.x + a * a * c.y;
    let floor_ = 1.0 / CAUSTIC_MAX_DENSITY;
    return sqrt(1.0 + floor_ * floor_) / sqrt(m * m + floor_ * floor_);
}

// Combined primary sun and shadowed extra-directional-light caustic gain (ADR-15783). Only called
// when `frame.extra_origin.w > 0.5`; with no extra lights bound, `caustic_receiver` runs alone.
fn caustic_receiver_with_extra(
    p: vec3<f32>,
    surface_y: f32,
    shift: vec2<f32>,
    body: Body,
    slot: u32,
    dist: f32,
    sun_vis: f32,
    sun_e: f32,
    amb_e: f32,
    sun_lit_rgb: vec3<f32>,
) -> vec3<f32> {
    let depth = surface_y - p.y;
    if (depth <= 0.02 || body.caustic.x <= 0.0) {
        return vec3<f32>(1.0);
    }
    let ctile = max(body.surface.y, 0.1) * max(body.caustic.y, 0.1);
    let footprint = dist * 2.0 * frame.depth.z * frame.screen.w;
    let lod = log2(max(footprint / (ctile / CAUSTIC_TILE), 1.0));
    var mask = 1.0 - smoothstep(1.5, 3.5, lod);
    let field = shore_field(slot);
    if (field >= 0) {
        let sd = shore_sample(field, p.xz);
        if (sd.z > 0.5) {
            mask = mask * smoothstep(0.02, 0.15, sd.x);
        }
    }
    if (mask <= 0.0) {
        return vec3<f32>(1.0);
    }
    let sigma = body.absorption.g + body.absorption.w;
    let ns = body.surface.x;
    let spread = body.caustic.z * CAUSTIC_CHROMA;

    // First pass: sum shadowed per-channel bed irradiance across sun, ambient and extra lights.
    var total_rgb = sun_lit_rgb + vec3<f32>(amb_e);
    var vis0 = 0.0;
    var vis1 = 0.0;
    var vis2 = 0.0;
    for (var li = 0u; li < 3u; li = li + 1u) {
        let row = frame.extra_dir[2u * li];
        if (row.w < 0.5) {
            continue;
        }
        let l = -normalize(row.xyz);
        if (l.y < 0.02) {
            continue;
        }
        let colour = frame.extra_dir[2u * li + 1u];
        let beam = refract(-l, vec3<f32>(0.0, 1.0, 0.0), 1.0 / WATER_IOR);
        let vis = shaft_extra_light_vis(colour.w, p, depth, beam, l);
        if (li == 0u) {
            vis0 = vis;
        } else if (li == 1u) {
            vis1 = vis;
        } else {
            vis2 = vis;
        }
        total_rgb = total_rgb + colour.rgb * (l.y * vis);
    }
    let denom = max(total_rgb, vec3<f32>(1.0e-4));

    var gain = vec3<f32>(1.0);
    let to_sun = frame.sun_dir.xyz;
    if (sun_e > 0.0 && sun_vis > 0.0 && to_sun.y >= 0.02) {
        let fade = caustic_depth_fade(depth, sigma, to_sun.y) * mask;
        if (fade > 0.0) {
            let r0 = sun_displacement(vec2<f32>(0.0), to_sun);
            let share = clamp(to_sun.y * 2.0, 0.0, 1.0) * sun_lit_rgb / denom;
            let amount = clamp(vec3<f32>(body.caustic.x * fade) * share, vec3<f32>(0.0), vec3<f32>(4.0));
            let dr = caustic_density_at(p.xz, depth * (1.0 - spread), ctile, ns, r0, shift);
            let dg = caustic_density_at(p.xz, depth, ctile, ns, r0, shift);
            let db = caustic_density_at(p.xz, depth * (1.0 + spread), ctile, ns, r0, shift);
            gain = gain + (vec3<f32>(dr, dg, db) - vec3<f32>(1.0)) * amount;
        }
    }
    for (var li = 0u; li < 3u; li = li + 1u) {
        let vis = select(select(vis2, vis1, li == 1u), vis0, li == 0u);
        if (vis <= 0.0) {
            continue;
        }
        let row = frame.extra_dir[2u * li];
        let l = -normalize(row.xyz);
        let colour = frame.extra_dir[2u * li + 1u];
        let fade = caustic_depth_fade(depth, sigma, l.y) * mask;
        if (fade <= 0.0) {
            continue;
        }
        let r0 = sun_displacement(vec2<f32>(0.0), l);
        let share = clamp(l.y * 2.0, 0.0, 1.0) * (colour.rgb * (l.y * vis)) / denom;
        let amount = clamp(vec3<f32>(body.caustic.x * fade) * share, vec3<f32>(0.0), vec3<f32>(4.0));
        let dr = caustic_density_extra(i32(li), p.xz, depth * (1.0 - spread), ctile, ns, r0, shift);
        let dg = caustic_density_extra(i32(li), p.xz, depth, ctile, ns, r0, shift);
        let db = caustic_density_extra(i32(li), p.xz, depth * (1.0 + spread), ctile, ns, r0, shift);
        gain = gain + (vec3<f32>(dr, dg, db) - vec3<f32>(1.0)) * amount;
    }
    return max(gain, vec3<f32>(0.0));
}

// Henyey-Greenstein phase function.
fn shaft_phase(cos_theta: f32) -> f32 {
    let g = 0.6;
    return (1.0 - g * g) / (4.0 * PI * pow(max(1.0 + g * g - 2.0 * g * cos_theta, 1.0e-3), 1.5));
}

// The sun shadow map's depth test at p (1 lit, 0 shadowed): outside the map lit, faded to lit
// over the outer 15 % of the square like the volumetric fog's cascade read. The march runs in the
// bodies' space; the map is the frame's, in its local space (`extra_origin.xyz` between them).
fn shadow_lit(p: vec3<f32>) -> f32 {
    let clip = shaft.light_vp * vec4<f32>(p - frame.extra_origin.xyz, 1.0);
    let ndc = clip.xyz / max(clip.w, 1.0e-5);
    let suv = vec2<f32>(ndc.x * 0.5 + 0.5, 1.0 - (ndc.y * 0.5 + 0.5));
    if (suv.x < 0.0 || suv.x > 1.0 || suv.y < 0.0 || suv.y > 1.0 || ndc.z < 0.0 || ndc.z > 1.0) {
        return 1.0;
    }
    let dims = vec2<i32>(textureDimensions(sun_shadow, 0));
    let texel = min(vec2<i32>(suv * vec2<f32>(dims)), dims - vec2<i32>(1));
    let stored = textureLoad(sun_shadow, texel, 0).r;
    if (ndc.z > stored + shaft.shadow.y) {
        if (shaft.shadow.z > 0.5) {
            return smoothstep(0.85, 1.0, max(abs(ndc.x), abs(ndc.y)));
        }
        return 0.0;
    }
    return 1.0;
}

// Whether the sun reaches q, `dq` metres under the surface, through the occluders of the sun
// shadow map (ADR-3251). Above the surface the light travels along `to_sun`, so a pier, a hull or
// a cliff is tested where the refracted beam to q crossed the surface, exactly. Below it the map
// can only be read along `to_sun`: a caster that lies between q and the sun and below the surface
// (a cave roof, a hull's keel) shadows q; one above the surface along that straight line is the
// first test's business and is ignored here, so it does not shadow q twice.
fn shaft_sun_visibility(q: vec3<f32>, dq: f32, beam: vec3<f32>, to_sun: vec3<f32>) -> f32 {
    let s = q + beam * (dq / min(beam.y, -1.0e-3));
    let above = shadow_lit(s);
    if (above <= 0.0) {
        return 0.0;
    }
    let cq = shaft.light_vp * vec4<f32>(q - frame.extra_origin.xyz, 1.0);
    let nq = cq.xyz / max(cq.w, 1.0e-5);
    let suv = vec2<f32>(nq.x * 0.5 + 0.5, 1.0 - (nq.y * 0.5 + 0.5));
    if (suv.x < 0.0 || suv.x > 1.0 || suv.y < 0.0 || suv.y > 1.0 || nq.z < 0.0 || nq.z > 1.0) {
        return above;
    }
    let dims = vec2<i32>(textureDimensions(sun_shadow, 0));
    let texel = min(vec2<i32>(suv * vec2<f32>(dims)), dims - vec2<i32>(1));
    let stored = textureLoad(sun_shadow, texel, 0).r;
    let c = q + to_sun * (dq / max(to_sun.y, 1.0e-3));
    let cc = shaft.light_vp * vec4<f32>(c - frame.extra_origin.xyz, 1.0);
    let crossing = cc.z / max(cc.w, 1.0e-5);
    if (nq.z > stored + shaft.shadow.y && stored > crossing + shaft.shadow.y) {
        return 0.0;
    }
    return above;
}

// Underwater sun shafts at half resolution (ADR-2432): a short march along the view ray in the
// water medium; each step adds the sun's scattering, lit by the same tile as the receivers (only
// the brightening above the ambient, so the medium keeps the base water column's light), dimmed
// by the water between the surface and the step and between the step and the eye. With a sun
// shadow bound the occluders cut the beam (ADR-3251); seen from above (ADR-3251, opt in) the march
// runs from where the view ray enters the water to what it sees below.
@compute @workgroup_size(8, 8, 1)
fn cs_caustic_shafts(@builtin(global_invocation_id) id: vec3<u32>) {
    let size = vec2<u32>(textureDimensions(shaft_out));
    if (id.x >= size.x || id.y >= size.y) {
        return;
    }
    if (shaft.march.y > 0.5) {
        textureStore(shaft_out, vec2<i32>(id.xy), vec4<f32>(shafts_from_above(id.xy, size), 0.0));
        return;
    }
    let slot = u32(frame.misc.w) - 2u;
    let body = bodies.b[min(slot, 15u)];
    let steps = u32(body.caustic.w);
    var rgb = vec3<f32>(0.0);
    if (frame.misc.w >= 1.5 && steps > 0u && body.caustic.x > 0.0) {
        let eye = frame.eye.xyz;
        let surface_y = frame.depth.w;
        let uv = (vec2<f32>(id.xy) + vec2<f32>(0.5)) / vec2<f32>(size);
        let d = textureLoad(depth_tex, texel_of(uv), 0);
        let p = world_at(uv, d);
        let to_p = p - eye;
        let scene_dist = min(length(to_p), 1.0e4);
        let dir = to_p / max(length(to_p), 1.0e-4);
        var surf_dist = 1.0e9;
        if (dir.y > 1.0e-4) {
            surf_dist = (surface_y - eye.y) / dir.y;
        }
        // Shafts fade out over a long path: the water is too dim to see them past that.
        let path = clamp(min(scene_dist, surf_dist), 0.0, 60.0);
        let sigma_t = body.absorption.rgb + vec3<f32>(body.absorption.w);
        let to_sun = frame.sun_dir.xyz;
        let ctile = max(body.surface.y, 0.1) * max(body.caustic.y, 0.1);
        let ns = body.surface.x;
        let n = f32(steps);
        let jitter = shaft_jitter(id.xy);
        let dt = path / n;
        if (frame.sun_dir.w > 0.0 && to_sun.y >= 0.02) {
            let beam = refract(-to_sun, vec3<f32>(0.0, 1.0, 0.0), 1.0 / WATER_IOR);
            let phase = shaft_phase(dot(beam, -dir));
            let r0 = sun_displacement(vec2<f32>(0.0), to_sun);
            var acc = vec3<f32>(0.0);
            for (var i = 0u; i < 16u; i = i + 1u) {
                if (i >= steps) {
                    break;
                }
                let t = (f32(i) + jitter) * dt;
                let q = eye + dir * t;
                let dq = surface_y - q.y;
                if (dq <= 0.0) {
                    continue;
                }
                let dens = caustic_density_at(q.xz, dq, ctile, ns, r0, vec2<f32>(0.0));
                var lift = max(dens - 1.0, 0.0) * smoothstep(0.02, 0.3, dq) * (1.0 - smoothstep(4.0, 12.0, dq));
                if (shaft.shadow.x > 0.5 && lift > 0.0) {
                    lift = lift * shaft_sun_visibility(q, dq, beam, to_sun);
                }
                acc = acc + lift * exp(-sigma_t * (dq / max(to_sun.y, 0.25) + t)) * dt;
            }
            rgb = body.scatter.rgb * frame.sun_color.rgb * (frame.sun_dir.w * body.absorption.w * phase * body.caustic.x) * acc;
        }
        // Extra directional lights' shafts, shadowed by their own atlas cascades (ADR-15783).
        if (frame.extra_origin.w > 0.5) {
            for (var li = 0u; li < 3u; li = li + 1u) {
                let row = frame.extra_dir[2u * li];
                if (row.w < 0.5) {
                    continue;
                }
                let l = -normalize(row.xyz);
                if (l.y < 0.02) {
                    continue;
                }
                let colour = frame.extra_dir[2u * li + 1u];
                let beam_l = refract(-l, vec3<f32>(0.0, 1.0, 0.0), 1.0 / WATER_IOR);
                let phase_l = shaft_phase(dot(beam_l, -dir));
                let r0_l = sun_displacement(vec2<f32>(0.0), l);
                var acc_l = vec3<f32>(0.0);
                for (var i = 0u; i < 16u; i = i + 1u) {
                    if (i >= steps) {
                        break;
                    }
                    let t = (f32(i) + jitter) * dt;
                    let q = eye + dir * t;
                    let dq = surface_y - q.y;
                    if (dq <= 0.0) {
                        continue;
                    }
                    let dens = caustic_density_extra(i32(li), q.xz, dq, ctile, ns, r0_l, vec2<f32>(0.0));
                    var lift = max(dens - 1.0, 0.0) * smoothstep(0.02, 0.3, dq) * (1.0 - smoothstep(4.0, 12.0, dq));
                    if (lift > 0.0) {
                        lift = lift * shaft_extra_light_vis(colour.w, q, dq, beam_l, l);
                    }
                    acc_l = acc_l + lift * exp(-sigma_t * (dq / max(l.y, 0.25) + t)) * dt;
                }
                rgb = rgb + body.scatter.rgb * colour.rgb * (body.absorption.w * phase_l * body.caustic.x) * acc_l;
            }
        }
    }
    textureStore(shaft_out, vec2<i32>(id.xy), vec4<f32>(rgb, 0.0));
}

// The march's jitter for texel `id`: the fixed interleaved-gradient pattern, shifted by the
// frame's offset when the history averages the frames (ADR-3251; offset 0 is the old pattern).
fn shaft_jitter(id: vec2<u32>) -> f32 {
    let base = fract(52.9829189 * fract(dot(vec2<f32>(id), vec2<f32>(0.06711056, 0.00583715))));
    if (shaft.march.x == 0.0) {
        return base;
    }
    return fract(base + shaft.march.x);
}

// Shafts seen from above (ADR-3251, opt in): the view ray enters the water at the flat level of
// the body in `shaft.march` and the march runs from there to what the pixel sees below, at most
// 60 m, lit and shadowed like the march under the surface. Pixels whose ray does not enter the
// water before it meets the scene get none.
fn shafts_from_above(id: vec2<u32>, size: vec2<u32>) -> vec3<f32> {
    let body = bodies.b[min(u32(shaft.march.w), 15u)];
    let steps = u32(body.caustic.w);
    if (steps == 0u || body.caustic.x <= 0.0) {
        return vec3<f32>(0.0);
    }
    let eye = frame.eye.xyz;
    let surface_y = shaft.march.z;
    let uv = (vec2<f32>(id) + vec2<f32>(0.5)) / vec2<f32>(size);
    let d = textureLoad(depth_tex, texel_of(uv), 0);
    let p = world_at(uv, d);
    let to_p = p - eye;
    let scene_dist = min(length(to_p), 1.0e4);
    let dir = to_p / max(length(to_p), 1.0e-4);
    if (dir.y > -1.0e-4 || eye.y <= surface_y) {
        return vec3<f32>(0.0);
    }
    let t0 = (eye.y - surface_y) / -dir.y;
    if (scene_dist <= t0) {
        return vec3<f32>(0.0);
    }
    let path = clamp(scene_dist - t0, 0.0, 60.0);
    let sigma_t = body.absorption.rgb + vec3<f32>(body.absorption.w);
    let to_sun = frame.sun_dir.xyz;
    // The view ray bends at the surface too; the march follows the refracted ray.
    let wdir = refract(dir, vec3<f32>(0.0, 1.0, 0.0), 1.0 / WATER_IOR);
    let ctile = max(body.surface.y, 0.1) * max(body.caustic.y, 0.1);
    let ns = body.surface.x;
    let dt = path / f32(steps);
    let jitter = shaft_jitter(id);
    let entry = eye + dir * t0;
    var rgb = vec3<f32>(0.0);
    if (frame.sun_dir.w > 0.0 && to_sun.y >= 0.02) {
        let beam = refract(-to_sun, vec3<f32>(0.0, 1.0, 0.0), 1.0 / WATER_IOR);
        let phase = shaft_phase(dot(beam, -wdir));
        let r0 = sun_displacement(vec2<f32>(0.0), to_sun);
        var acc = vec3<f32>(0.0);
        for (var i = 0u; i < 16u; i = i + 1u) {
            if (i >= steps) {
                break;
            }
            let t = (f32(i) + jitter) * dt;
            let q = entry + wdir * t;
            let dq = surface_y - q.y;
            if (dq <= 0.0) {
                continue;
            }
            let dens = caustic_density_at(q.xz, dq, ctile, ns, r0, vec2<f32>(0.0));
            var lift = max(dens - 1.0, 0.0) * smoothstep(0.02, 0.3, dq) * (1.0 - smoothstep(4.0, 12.0, dq));
            if (shaft.shadow.x > 0.5 && lift > 0.0) {
                lift = lift * shaft_sun_visibility(q, dq, beam, to_sun);
            }
            acc = acc + lift * exp(-sigma_t * (dq / max(to_sun.y, 0.25) + t)) * dt;
        }
        rgb = body.scatter.rgb * frame.sun_color.rgb * (frame.sun_dir.w * body.absorption.w * phase * body.caustic.x) * acc;
    }
    if (frame.extra_origin.w > 0.5) {
        for (var li = 0u; li < 3u; li = li + 1u) {
            let row = frame.extra_dir[2u * li];
            if (row.w < 0.5) {
                continue;
            }
            let l = -normalize(row.xyz);
            if (l.y < 0.02) {
                continue;
            }
            let colour = frame.extra_dir[2u * li + 1u];
            let beam_l = refract(-l, vec3<f32>(0.0, 1.0, 0.0), 1.0 / WATER_IOR);
            let phase_l = shaft_phase(dot(beam_l, -wdir));
            let r0_l = sun_displacement(vec2<f32>(0.0), l);
            var acc_l = vec3<f32>(0.0);
            for (var i = 0u; i < 16u; i = i + 1u) {
                if (i >= steps) {
                    break;
                }
                let t = (f32(i) + jitter) * dt;
                let q = entry + wdir * t;
                let dq = surface_y - q.y;
                if (dq <= 0.0) {
                    continue;
                }
                let dens = caustic_density_extra(i32(li), q.xz, dq, ctile, ns, r0_l, vec2<f32>(0.0));
                var lift = max(dens - 1.0, 0.0) * smoothstep(0.02, 0.3, dq) * (1.0 - smoothstep(4.0, 12.0, dq));
                if (lift > 0.0) {
                    lift = lift * shaft_extra_light_vis(colour.w, q, dq, beam_l, l);
                }
                acc_l = acc_l + lift * exp(-sigma_t * (dq / max(l.y, 0.25) + t)) * dt;
            }
            rgb = rgb + body.scatter.rgb * colour.rgb * (body.absorption.w * phase_l * body.caustic.x) * acc_l;
        }
    }
    return rgb;
}

// Temporal accumulation of the shaft march (ADR-3251, opt in): the history is reprojected by the
// end of the texel's march path (exact for a turning camera, the path's far end's parallax for a
// moving one), clamped to this frame's 3 x 3 neighbourhood so moved light does not ghost, and
// averaged with this frame by 1 / n over at most `shaft.history.y` frames. Invalid history (a
// camera cut, a new target, the eye crossing the surface) restarts at this frame.
@compute @workgroup_size(8, 8, 1)
fn cs_shaft_resolve(@builtin(global_invocation_id) id: vec3<u32>) {
    let size = vec2<i32>(textureDimensions(shaft_hist_out));
    let ij = vec2<i32>(id.xy);
    if (ij.x >= size.x || ij.y >= size.y) {
        return;
    }
    let cur = textureLoad(shaft_raw, ij, 0).rgb;
    var lo = cur;
    var hi = cur;
    for (var dy = -1; dy <= 1; dy = dy + 1) {
        for (var dx = -1; dx <= 1; dx = dx + 1) {
            let c = textureLoad(shaft_raw, clamp(ij + vec2<i32>(dx, dy), vec2<i32>(0), size - vec2<i32>(1)), 0).rgb;
            lo = min(lo, c);
            hi = max(hi, c);
        }
    }
    var out = vec4<f32>(cur, 1.0);
    if (shaft.history.x > 0.5) {
        let uv = (vec2<f32>(id.xy) + vec2<f32>(0.5)) / vec2<f32>(size);
        let d = textureLoad(depth_tex, texel_of(uv), 0);
        let p = world_at(uv, d);
        let eye = frame.eye.xyz;
        let to_p = p - eye;
        let len = length(to_p);
        let end = eye + to_p / max(len, 1.0e-4) * clamp(len, 0.1, 60.0);
        let prev = shaft.prev_view_proj * vec4<f32>(end, 1.0);
        if (prev.w > 1.0e-5) {
            let puv = vec2<f32>(prev.x / prev.w * 0.5 + 0.5, 0.5 - prev.y / prev.w * 0.5);
            if (puv.x >= 0.0 && puv.x < 1.0 && puv.y >= 0.0 && puv.y < 1.0) {
                let h = textureLoad(shaft_hist, vec2<i32>(puv * vec2<f32>(size)), 0);
                let n = min(h.a + 1.0, max(shaft.history.y, 1.0));
                out = vec4<f32>(mix(clamp(h.rgb, lo, hi), cur, 1.0 / n), n);
            }
        }
    }
    textureStore(shaft_hist_out, ij, out);
}

fn finish(rgb: vec3<f32>, alpha: f32) -> vec4<f32> {
    var c = max(rgb, vec3<f32>(0.0));
    if (frame.mode.w > 0.5) {
        c = vec3<f32>(1.0) - exp(-c);
        if (frame.mode.w > 1.5) {
            c = pow(c, vec3<f32>(1.0 / 2.2));
        }
    }
    let a = clamp(alpha, 0.0, 1.0);
    return vec4<f32>(c * a, a);
}

// The shallow-water draw adds the suspended grains to the same coefficients on
// both sides of the surface. Clear columns retain the body's exact arithmetic.
fn column_extinction(body: Body, suspended: f32) -> vec3<f32> {
    let clear = body.absorption.rgb + vec3<f32>(body.absorption.w);
    // @shallow-extinction
    return clear;
}

fn column_albedo(body: Body, sigma_t: vec3<f32>, suspended: f32) -> vec3<f32> {
    let divisor = max(sigma_t, vec3<f32>(1.0e-4));
    // @shallow-albedo
    return body.absorption.w / divisor;
}

// Light at the eye's depth, as the water's scattering sees it, and the radiance of an endless
// water column: what the eye sees looking sideways under water. The extra directional lights
// (ADR-10495) add their light entering the water, attenuated by the eye's depth.
fn volume_radiance(body: Body, eye_depth: f32, suspended: f32) -> vec3<f32> {
    let sigma_t = column_extinction(body, suspended);
    let to_sun = frame.sun_dir.xyz;
    let down = exp(-sigma_t * eye_depth / max(to_sun.y, 0.25));
    let light_in = (frame.sun_dir.w * max(to_sun.y, 0.0) * frame.sun_color.rgb * down
        + vec3<f32>(frame.sun_color.w) * exp(-sigma_t * eye_depth)) / PI
        + water_extra_column_light(sigma_t, eye_depth);
    let single = column_albedo(body, sigma_t, suspended);
    return body.scatter.rgb * light_in * single;
}

// The extra directional lights' share of the column's in-scatter light (ADR-10495): the same
// shadowed irradiance the surface receives (`water_extra_lights`' `light_in`), attenuated by the
// eye's depth, with the shadow test taken at the eye (a light that does not reach the eye adds
// nothing).
fn water_extra_column_light(sigma_t: vec3<f32>, eye_depth: f32) -> vec3<f32> {
    if (frame.extra_origin.w < 0.5) {
        return vec3<f32>(0.0);
    }
    let up = vec3<f32>(0.0, 1.0, 0.0);
    var light_in = vec3<f32>(0.0);
    for (var i = 0u; i < 3u; i = i + 1u) {
        let row = frame.extra_dir[2u * i];
        if (row.w < 0.5) {
            continue;
        }
        let l = -normalize(row.xyz);
        if (l.y <= 0.0) {
            continue;
        }
        let colour = frame.extra_dir[2u * i + 1u];
        let vis = water_extra_light_vis(colour.w, frame.eye.xyz, up, l);
        if (vis <= 0.0) {
            continue;
        }
        let down = exp(-sigma_t * eye_depth / max(l.y, 0.25));
        light_in = light_in + colour.rgb * (l.y * vis / PI) * down;
    }
    return light_in;
}

// Whether the eye is on the underside of the surface (ADR-17421). A ribbon can
// be steep, so the elevations of the eye and the fragment do not tell: an eye beneath the slope is
// higher than the lower reach, and an eye in front of its foot is lower than the upper reach. The
// mesh winds every ribbon triangle downward (`mesh.rs`), so the rasterizer's front face is the
// underside. Every other body tests the eye against the plane through the fragment with the normal
// `up`: a mesh's triangle, which can wind either way, or the level.
fn eye_beneath(half_width: f32, to_eye: vec3<f32>, up: vec3<f32>, front_face: bool) -> bool {
    return select(dot(to_eye, up) < 0.0, front_face, half_width < PLANE_HALF_WIDTH);
}

// The rise of a ribbon's surface per meter along x and z; zero on every other body.
fn ribbon_gradient(right: vec2<f32>, grade: f32) -> vec2<f32> {
    return vec2<f32>(right.y, -right.x) * grade;
}

// The part of a ribbon's gradient that the top side is shaded with: all of it where the surface
// falls toward the eye, none where it falls away. From downhill a level normal would face away
// from the eye and leave only the mirror; from uphill the level normal is close enough.
fn gradient_toward_eye(gradient: vec2<f32>, v: vec3<f32>) -> vec2<f32> {
    let downhill = -dot(gradient, v.xz) / max(length(gradient), 1.0e-6);
    return gradient * clamp(downhill, 0.0, 1.0);
}

// Height of the plane through the surface point `s` over (or under) the point `xz`.
fn surface_over(s: vec3<f32>, gradient: vec2<f32>, xz: vec2<f32>) -> f32 {
    return s.y + dot(gradient, xz - s.xz);
}

// Depth of the eye under the surface whose underside it sees at `s`: under a ribbon the depth the
// fog pass uses when the eye is in that ribbon's water, else the depth under the local slope.
fn eye_depth_under(slot: u32, half_width: f32, s: vec3<f32>, gradient: vec2<f32>) -> f32 {
    let inside = half_width < PLANE_HALF_WIDTH && u32(frame.misc.w) == slot + 2u;
    let level = select(surface_over(s, gradient, frame.eye.xz), frame.depth.w, inside);
    return max(level - frame.eye.y, 0.0);
}

// The surface seen from below (ADR-2342): inside the critical angle a window shows the sky or
// the scene above, refracted and dimmed by the water between; outside it the surface mirrors the
// water column (total internal reflection).
fn underside(body: Body, suspended: f32, n: vec3<f32>, v: vec3<f32>, s: vec3<f32>, eye_depth: f32, d_scene: f32, uv: vec2<f32>) -> vec4<f32> {
    let sigma_t = column_extinction(body, suspended);
    let volume = volume_radiance(body, eye_depth, suspended);
    let dist = max(length(frame.eye.xyz - s), 1.0e-3);
    let trans = exp(-sigma_t * dist);
    let cos_i = clamp(dot(-n, v), 0.0, 1.0);
    let t = refract(-v, -n, WATER_IOR);
    let inside = dot(t, t) > 1.0e-6;
    // Schlick inside the window, a smooth rise to 1 over the last degrees before total reflection.
    let sin_t = WATER_IOR * sqrt(max(1.0 - cos_i * cos_i, 0.0));
    let window = 1.0 - smoothstep(0.92, 1.0, sin_t);
    let f = mix(1.0, fresnel(cos_i, WATER_F0), window);
    var above = sky(select(vec3<f32>(0.0, 1.0, 0.0), t, inside));
    let composite = frame.mode.x > 0.5 && body.tier.x > 1.5;
    let sky_px = d_scene >= 1.0;
    if (composite && !sky_px && inside) {
        above = textureSampleLevel(scene_tex, clamp_samp, uv, 0.0).rgb;
    }
    let inscatter = volume * (vec3<f32>(1.0) - trans);
    // The shaft pass's radiance for the column between the eye and this surface (ADR-2432); the
    // fog pass adds it under a blended surface itself.
    var shafts = vec3<f32>(0.0);
    if (body.caustic.x > 0.0 && body.caustic.w > 0.5) {
        shafts = textureSampleLevel(shaft_tex, clamp_samp, uv, 0.0).rgb;
    }
    if (composite) {
        return finish(f * volume + (1.0 - f) * (above * trans + inscatter + shafts), 1.0);
    }
    // Blend: the fog pass has already laid the water column over the target; the surface only adds
    // what it mirrors.
    return finish(volume, f);
}

@vertex
fn vs_fog(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    let p = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    return vec4<f32>(p * 2.0 - vec2<f32>(1.0), 0.0, 1.0);
}

// The water column between the eye and what it sees, while the eye is under a surface (ADR-2342):
// Beer-Lambert along the ray to the scene or to the surface above, plus the column's in-scatter.
// With a body's caustics on (ADR-2432) the scene below the surface takes the focused sun and the
// column adds the shaft pass's radiance.
@fragment
fn fs_fog(@builtin(position) clip: vec4<f32>) -> @location(0) vec4<f32> {
    if (frame.misc.w < 1.5) {
        discard;
    }
    let body = bodies.b[min(u32(frame.misc.w) - 2u, 15u)];
    let eye = frame.eye.xyz;
    let surface_y = frame.depth.w;
    let uv = clip.xy * frame.screen.zw;
    let d = textureLoad(depth_tex, texel_of(uv), 0);
    let p = world_at(uv, d);
    let to_p = p - eye;
    let scene_dist = min(length(to_p), 1.0e4);
    let dir = to_p / max(length(to_p), 1.0e-4);
    var surf_dist = 1.0e9;
    if (dir.y > 1.0e-4) {
        surf_dist = (surface_y - eye.y) / dir.y;
    }
    let path = max(min(scene_dist, surf_dist), 0.0);
    let suspended = 0.0; // @shallow-fog
    let sigma_t = column_extinction(body, suspended);
    let trans = exp(-sigma_t * path);
    let volume = volume_radiance(body, max(surface_y - eye.y, 0.0), suspended);
    let inscatter = volume * (vec3<f32>(1.0) - trans);
    var shafts = vec3<f32>(0.0);
    var gain = vec3<f32>(1.0);
    if (body.caustic.x > 0.0) {
        if (body.caustic.w > 0.5) {
            shafts = textureSampleLevel(shaft_tex, clamp_samp, uv, 0.0).rgb;
        }
        if (d < 1.0 && p.y < surface_y) {
            // What lies under the surface is lit by the focused sun and any bound extra
            // directional lights (ADR-2432, ADR-15783).
            let slot_u = min(u32(frame.misc.w) - 2u, 15u);
            if (frame.extra_origin.w > 0.5) {
                let sun_lit_rgb = frame.sun_color.rgb * (frame.sun_dir.w * max(frame.sun_dir.y, 0.0));
                gain = caustic_receiver_with_extra(p, surface_y, vec2<f32>(0.0), body, slot_u, scene_dist, 1.0, frame.sun_dir.w, frame.sun_color.w, sun_lit_rgb);
            } else {
                let sun_share = clamp(frame.sun_dir.y * 2.0, 0.0, 1.0) * frame.sun_dir.w / max(frame.sun_dir.w + frame.sun_color.w, 1.0e-4);
                gain = caustic_receiver(p, surface_y, vec2<f32>(0.0), body, slot_u, scene_dist, sun_share);
            }
        }
    }
    if (frame.mode.x > 0.5 && body.tier.x > 1.5) {
        let scene = textureSampleLevel(scene_tex, clamp_samp, uv, 0.0).rgb;
        return finish(scene * gain * trans + inscatter + shafts, 1.0);
    }
    let opacity = 1.0 - dot(trans, vec3<f32>(0.3333));
    return finish((inscatter + shafts) / max(opacity, 1.0e-3), opacity);
}

// ---- Lava (ADR-14606) ----

fn lava_hash(v: u32) -> u32 {
    let state = v * 747796405u + 2891336453u;
    let word = ((state >> ((state >> 28u) + 4u)) ^ state) * 277803737u;
    return (word >> 22u) ^ word;
}

// Worley F1 and F2 at q (cell units): distances to the nearest two jittered feature points.
fn lava_worley(q: vec2<f32>) -> vec2<f32> {
    let c = vec2<i32>(floor(q));
    var f1 = 1.0e9;
    var f2 = 1.0e9;
    for (var dj = -1; dj <= 1; dj = dj + 1) {
        for (var di = -1; di <= 1; di = di + 1) {
            let i = c.x + di;
            let j = c.y + dj;
            let h = lava_hash(u32(i) + lava_hash(u32(j)));
            let p = vec2<f32>(f32(i) + f32(h & 0xffffu) / 65535.0, f32(j) + f32(h >> 16u) / 65535.0);
            let d = length(p - q);
            if (d < f1) {
                f2 = f1;
                f1 = d;
            } else if (d < f2) {
                f2 = d;
            }
        }
    }
    return vec2<f32>(f1, f2);
}

// Heat (x) and crust cover (y) of the still crust pattern at xz; `fine_fade` (0..1) fades the plates'
// fine cracks out where a pixel covers them.
fn lava_heat(xz: vec2<f32>, scale: f32, coverage: f32, glow: f32, fine_fade: f32) -> vec2<f32> {
    let sc = max(scale, 0.05);
    let f = lava_worley(xz / sc);
    let edge = f.y - f.x;
    let w = 0.02 + 0.73 * (1.0 - clamp(coverage, 0.0, 1.0));
    let crust = smoothstep(w, w + 0.12, edge);
    let melt = 1.0 - 0.6 * smoothstep(0.0, w + 0.12, edge);
    var fine = 0.0;
    if (fine_fade > 0.0) {
        let g = lava_worley(xz / (0.37 * sc) + vec2<f32>(3.1, 7.7));
        fine = 0.3 * (1.0 - smoothstep(0.0, 0.07, g.y - g.x)) * fine_fade;
    }
    let plate = max(glow, fine * (0.3 + 0.7 * sqrt(glow)));
    return vec2<f32>(melt * (1.0 - crust) + plate * crust, crust);
}

// The lava surface at s: the crust advected by `flow` in two layers, its melt emitting along the
// temperature ramp, its plates lit by the sun and sky. Opaque; a ribbon fades over its last 18 cm.
fn lava_surface(body: Body, s: vec3<f32>, flow: vec2<f32>, dist: f32, lateral: f32, half_w: f32) -> vec4<f32> {
    let scale = body.lava_emit.w;
    let coverage = body.lava_crust.w;
    let glow = body.lava_ramp.w;
    // Pixel footprint (m): below it the cracks alias, so the pattern fades to its mean
    // radiance and crust cover (ADR-14653). The mean is of the radiance, not of the heat: the
    // ramp is convex, so the mean heat raised to it is darker and redder than the pattern.
    let footprint = dist * 2.0 * frame.depth.z * frame.screen.w;
    let detail = 1.0 - smoothstep(0.08 * scale, 0.5 * scale, footprint);
    let fine_fade = 1.0 - smoothstep(0.03 * scale, 0.18 * scale, footprint);
    let da = flow * (frame.lava.x * LAVA_CYCLE_SECS);
    let db = flow * (frame.lava.y * LAVA_CYCLE_SECS);
    let ha = lava_heat(s.xz - da, scale, coverage, glow, fine_fade);
    let hb = lava_heat(s.xz - db + LAVA_LAYER_B, scale, coverage, glow, fine_fade);
    let hc = ha * frame.lava.z + hb * (1.0 - frame.lava.z);
    let heat = clamp(hc.x, 0.0, 1.0);
    let ramp = mix(body.lava_mean.rgb, pow(vec3<f32>(heat), body.lava_ramp.rgb), detail);
    let emit = body.lava_emit.rgb * ramp * frame.lava.w;
    let crust = mix(body.lava_mean.w, hc.y, detail);
    // Crust is rock: the same sun visibility and extra lights as the water path. With visibility 1
    // and no extra light the product matches the unshadowed sun-plus-ambient term.
    let to_sun = frame.sun_dir.xyz;
    let composite = frame.mode.x > 0.5 && body.tier.x > 1.5;
    let sun_vis = select(1.0, sun_visibility(s + vec3<f32>(0.0, 0.02, 0.0), to_sun, body.tier.z), composite);
    let sun_term = frame.sun_dir.w * max(to_sun.y, 0.0) * sun_vis * frame.sun_color.rgb
        + vec3<f32>(frame.sun_color.w);
    var lit = body.lava_crust.rgb / PI * sun_term;
    if (frame.extra_origin.w > 0.5) {
        let extra = water_extra_lights(
            s, vec3<f32>(0.0, 1.0, 0.0), vec3<f32>(0.0, 1.0, 0.0), 1.0, 1.0, 0.0);
        lit = lit + body.lava_crust.rgb * extra.light_in;
    }
    var alpha = 1.0;
    if (half_w < PLANE_HALF_WIDTH) {
        alpha = 1.0 - smoothstep(half_w - 0.18, half_w, abs(lateral));
    }
    return finish(emit + lit * crust, alpha);
}

// ---- Sub-pixel sun glitter (ADR-16306, ADR-16318; Cox–Munk 1954 + Deliot–Belcour 2023) ----
// Mirror of `regia_terrain::water_body::glitter` and of `gpu/water.wgsl`'s `glitter_*`: the wind-driven
// slope distribution spreads the sun's reflection into the long glitter path far off, and Poisson
// sparks over world-space cells give it the discrete shimmer near the camera. The constants and
// functions match the Rust side; `water_body::glitter::tests::wgsl_mirrors_the_cpu_reference` keeps
// `water.wgsl` identical, and `water_body/gpu.rs` keeps this copy parse-checked.
const SUN_DISC_RADIUS: f32 = 0.00465;
const SPARK_DENSITY: f32 = 10000.0;
const SPARK_FACET: f32 = 0.01;
const SPARK_CHANGES: f32 = 10.0;

// The total Cox–Munk mean-square slope, both axes: `0.003 + 0.00508 u`.
fn glitter_mss_total(wind: f32) -> f32 {
    return 0.003 + 0.00508 * max(wind, 0.0);
}

// The slope covariance `(σx², σz², σxz)` in world `(x, z)` space, for wind `speed` m/s toward
// `dir` (unit). Upwind `0.00316 u` and crosswind `0.003 + 0.00192 u` are rotated onto the world
// axes, so the glitter path is longer along the wind.
fn glitter_spread(speed: f32, dir: vec2<f32>) -> vec3<f32> {
    let u = 0.00316 * max(speed, 0.0);
    let c = 0.003 + 0.00192 * max(speed, 0.0);
    let cx = dir.x;
    let cz = dir.y;
    return vec3<f32>(u * cx * cx + c * cz * cz, u * cz * cz + c * cx * cx, (u - c) * cx * cz);
}

// The share of the sun's light reflected toward `to_eye` (unit) per unit sun irradiance per
// steradian, for a resolved normal `normal` and slope covariance `spread`. `(share, reach)`;
// `reach` is the squared Mahalanobis distance of the needed slope.
fn glitter_share(to_eye: vec3<f32>, to_sun: vec3<f32>, normal: vec3<f32>, spread: vec3<f32>) -> vec2<f32> {
    var h = to_eye + to_sun;
    let hlen = length(h);
    if (!(hlen > 1e-6) || normal.y < 0.05) {
        return vec2<f32>(0.0, 1.0e30);
    }
    h = h / hlen;
    let cos_view = dot(to_eye, normal);
    let cos_tilt = dot(h, normal);
    let det = spread.x * spread.y - spread.z * spread.z;
    if (h.y < 0.02 || cos_view <= 0.0 || cos_tilt <= 0.0 || !(det > 1e-12)) {
        return vec2<f32>(0.0, 1.0e30);
    }
    let sx = normal.x / normal.y - h.x / h.y;
    let sz = normal.z / normal.y - h.z / h.y;
    let reach = (spread.y * sx * sx - 2.0 * spread.z * sx * sz + spread.x * sz * sz) / det;
    let density = exp(-0.5 * reach) / (6.28318531 * sqrt(det));
    let share = density / (4.0 * max(cos_view, 0.05) * cos_tilt * cos_tilt * cos_tilt * cos_tilt);
    return vec2<f32>(share, reach);
}

// The share of facets whose half vector falls inside the sun's disc, `disc_radius` radians, from
// the glitter's `share`: the slope density there times the disc's slope area, capped at 1.
fn glitter_catching(share: f32, to_eye: vec3<f32>, to_sun: vec3<f32>, normal: vec3<f32>, disc_radius: f32) -> f32 {
    if (!(share > 0.0)) {
        return 0.0;
    }
    let hv = to_eye + to_sun;
    let hlen = length(hv);
    if (!(hlen > 1e-6)) {
        return 0.0;
    }
    let h = hv / hlen;
    let cos_view = dot(to_eye, normal);
    let cos_tilt = dot(h, normal);
    let caught = share * max(cos_view, 0.05) * cos_tilt * 3.14159265 * disc_radius * disc_radius;
    return min(caught, 1.0);
}

// A deterministic hash of three whole numbers to `[0, 1)` (the PCG output function).
fn glitter_hash(a: u32, b: u32, c: u32) -> f32 {
    var v = a * 747796405u + 2891336453u;
    v = v ^ (b * 2654435769u);
    v = v * 747796405u + 2891336453u;
    v = v ^ (c * 3266489917u);
    v = ((v >> ((v >> 28u) + 4u)) ^ v) * 277803737u;
    v = (v >> 22u) ^ v;
    return f32(v >> 8u) * (1.0 / 16777216.0);
}

// A Poisson-distributed count of mean `mean`, divided by the mean (1 on average), from two uniform
// samples. Small means are counted out exactly; large ones by the normal approximation.
fn glitter_poisson(mean: f32, u1: f32, u2: f32) -> f32 {
    if (!(mean > 0.0)) {
        return 0.0;
    }
    if (mean > 32.0) {
        let z = sqrt(-2.0 * log(max(u1, 1.0e-7))) * cos(6.28318531 * u2);
        return max(1.0 + z / sqrt(mean), 0.0);
    }
    var term = exp(-mean);
    var sum = term;
    var k = 0.0;
    for (var i = 0; i < 80; i = i + 1) {
        if (u1 <= sum) {
            break;
        }
        k = k + 1.0;
        term = term * mean / k;
        sum = sum + term;
    }
    return k / mean;
}

// A spark's soft round dot inside its cell; over the cell it averages 1.
fn glitter_dot(in_cell: vec2<f32>, ix: u32, iz: u32, seed: u32) -> f32 {
    let radius = 0.35 + 0.15 * glitter_hash(ix, iz, seed + 2u);
    let room = 1.0 - 2.0 * radius;
    let dx = in_cell.x - (radius + room * glitter_hash(ix, iz, seed + 3u));
    let dz = in_cell.y - (radius + room * glitter_hash(iz, ix, seed + 4u));
    var edge = (sqrt(dx * dx + dz * dz) / radius - 0.7) * (1.0 / 0.3);
    edge = clamp(edge, 0.0, 1.0);
    return (1.0 - edge * edge * (3.0 - 2.0 * edge)) / (0.727 * 3.14159265 * radius * radius);
}

// How round a cell's sparks are drawn for a pixel `footprint` metres across.
fn glitter_round(cell: f32, footprint: f32) -> f32 {
    return clamp(cell / footprint - 2.0, 0.0, 1.0);
}

// The sun-glitter multiplier at `position`: the Poisson counts of the world-space cells over the
// numbers expected. `level` is the cell size's exponent (for the hash).
fn glitter_level(position: vec2<f32>, cell: f32, level: i32, per_area: f32, time: f32, round: f32) -> f32 {
    let cx = floor(position.x / cell);
    let cz = floor(position.y / cell);
    let ix = bitcast<u32>(i32(cx));
    let iz = bitcast<u32>(i32(cz));
    let il = bitcast<u32>(level + 64);
    let mean = per_area * cell * cell;
    let turns = time * SPARK_CHANGES + glitter_hash(ix, iz, il ^ 0x9e3779b9u);
    let whole = floor(turns);
    var fade = turns - whole;
    fade = fade * fade * (3.0 - 2.0 * fade);
    let t0 = u32(whole);
    let t1 = t0 + 1u;
    var a = glitter_poisson(mean, glitter_hash(ix, iz, il * 131u + t0 * 7919u), glitter_hash(iz, ix, il * 137u + t0 * 7919u + 1u));
    var b = glitter_poisson(mean, glitter_hash(ix, iz, il * 131u + t1 * 7919u), glitter_hash(iz, ix, il * 137u + t1 * 7919u + 1u));
    if (round > 0.0) {
        let in_cell = vec2<f32>(position.x / cell - cx, position.y / cell - cz);
        if (a > 0.0) {
            a = a * (1.0 + round * (glitter_dot(in_cell, ix, iz, il * 139u + t0 * 7919u) - 1.0));
        }
        if (b > 0.0) {
            b = b * (1.0 + round * (glitter_dot(in_cell, ix, iz, il * 139u + t1 * 7919u) - 1.0));
        }
    }
    return a + (b - a) * fade;
}

// The sun-glitter multiplier at `position` for a pixel `footprint` metres across, where a share
// `catching` of the facets catch the sun: two cell sizes a power of two apart are blended, never
// smaller than a facet, capped at `most`.
fn glitter_spark(position: vec2<f32>, footprint: f32, catching: f32, time: f32, most: f32) -> f32 {
    let per_area = SPARK_DENSITY * catching;
    if (!(per_area > 0.0) || !(footprint > 0.0)) {
        return 1.0;
    }
    let size = log2(max(footprint, SPARK_FACET));
    let lower = floor(size);
    let blend = size - lower;
    let level = i32(lower);
    let cell_a = exp2(lower);
    let cell_b = exp2(lower + 1.0);
    let a = glitter_level(position, cell_a, level, per_area, time, glitter_round(cell_a, footprint));
    let b = glitter_level(position, cell_b, level + 1, per_area, time, glitter_round(cell_b, footprint));
    return min(a + (b - a) * blend, most);
}

// The glitter's LEAN spread (ADR-16318): the Cox–Munk total minus the resolved surface's mean-square
// slope, clamped at zero, so `resolved + unresolved = total` and water stays the same brightness as
// detail fades with distance. `wind` is `ocean.wind`.
fn glitter_unresolved_spread(wind: vec4<f32>, resolved: f32) -> vec3<f32> {
    let total = glitter_mss_total(wind.x);
    let unresolved = max(total - resolved, 0.0);
    let scale = unresolved / max(total, 1.0e-6);
    return glitter_spread(wind.x, wind.yz) * scale;
}

// The still triangle height travels separately so a wake or world lift tilts the normal once.
fn base_normal(in: VsOut, mesh: bool) -> vec3<f32> {
    let p = vec3<f32>(in.world.x, in.rest.x, in.world.z);
    let n = cross(dpdy(p), dpdx(p));
    if (mesh && dot(n, n) > 1.0e-20) {
        return normalize(select(n, -n, n.y < 0.0));
    }
    return vec3<f32>(0.0, 1.0, 0.0);
}

// Water over the bed: `bed` below the rest level, plus how far a mesh, a turned swell and the world
// displacement (`lift`) raise the surface. Color and depth passes must expose the same sand on
// retreat and cover the same sand in a flood.
fn shore_depth(f: i32, b: u32, bed: f32, in: VsOut, lift: f32) -> f32 {
    var depth = bed + lift;
    if (bodies.b[b].glitter.y > 0.5) {
        depth += in.rest.x - shore.f[2u * u32(f)].w;
    } else if (shore.flags.x > 0.5 && swell.b[b].level.y > 0.5) {
        depth += in.rise;
    } else {
        return depth;
    }
    if (depth <= 0.0) {
        discard;
    }
    return depth;
}

fn clip_shore(in: VsOut) {
    let b = min(in.body, 15u);
    let f = shore_field(b);
    if (f >= 0 && (bodies.b[b].glitter.y > 0.5 || (shore.flags.x > 0.5 && swell.b[b].level.y > 0.5))) {
        _ = shore_depth(f, b, shore_sample(f, in.world.xz).x, in, world_lift(in.world.xz));
    }
}

@fragment
fn fs_main(in: VsOut, @builtin(front_facing) front_face: bool) -> @location(0) vec4<f32> {
    let body = bodies.b[min(in.body, 15u)];
    let eye = frame.eye.xyz;
    let s = in.world;
    let mesh = body.glitter.y > 0.5; // @shallow-mesh
    let base_n = base_normal(in, mesh);
    let to_eye = eye - s;
    let dist_s = max(length(to_eye), 1.0e-4);
    let v = to_eye / dist_s;
    let px = vec2<i32>(in.clip.xy);
    let uv = in.clip.xy * frame.screen.zw;
    let tile = max(body.surface.y, 0.1);

    // ---- Obstacles: flow deflection, standing waves, whitewater (no texture reads here) ----
    var flow = in.flow;
    var wave_grad = vec2<f32>(0.0);
    var foam = 0.0;
    let wake = wake_at(min(in.body, 15u), s.xz);
    wave_grad += wake.yz;
    foam += wake.w;
    let speed = length(in.flow);
    let n_obs = min(u32(frame.mode.z), u32(body.tier.w));
    if (speed > 0.02 && n_obs > 0u) {
        let fdir = in.flow / speed;
        let side = vec2<f32>(-fdir.y, fdir.x);
        let lambda = clamp(TAU * speed * speed / GRAVITY, 0.15, 3.0);
        let k = TAU / lambda;
        let head = speed * speed / (2.0 * GRAVITY);
        let e = 0.02;
        for (var i = 0u; i < 64u; i = i + 1u) {
            if (i >= n_obs) {
                break;
            }
            let o = obstacles.o[i];
            let d = s.xz - o.xy;
            let reach = o.z * 6.0 + 4.0 * lambda + 1.0;
            if (dot(d, d) > reach * reach) {
                continue;
            }
            // Potential flow around a cylinder of radius a: the free stream bends around it.
            let r2 = max(dot(d, d), o.z * o.z);
            let du = dot(d, fdir);
            let dw = dot(d, side);
            let a2r4 = o.z * o.z / (r2 * r2);
            flow = flow + speed * a2r4 * (-(du * du - dw * dw) * fdir - 2.0 * du * dw * side);
            let shimmer = 0.85 + 0.15 * sin(TAU * 0.5 * frame.eye.w + f32(i) * 1.7);
            let amp = head * o.w * shimmer;
            let hx = standing(d + vec2<f32>(e, 0.0), o.z, fdir, k, lambda)
                - standing(d - vec2<f32>(e, 0.0), o.z, fdir, k, lambda);
            let hz = standing(d + vec2<f32>(0.0, e), o.z, fdir, k, lambda)
                - standing(d - vec2<f32>(0.0, e), o.z, fdir, k, lambda);
            wave_grad = wave_grad + amp * vec2<f32>(hx, hz) / (2.0 * e);
            foam = foam + whitewater(d, o.z, fdir) * min(speed / 0.6, 1.0) * o.w;
        }
    }

    // ---- Swell (ADR-1620): the trochoidal surface's slope and crest foam ----
    let sb = min(in.body, 15u);
    let sfield = shore_field(sb);
    let swash_w = swash_strip_weight(s.xz);
    var ocean_lost = 0.0;
    if (swell.b[sb].level.y > 0.5) {
        let footprint = dist_s * 2.0 * frame.depth.z * frame.screen.w;
        let sh = shore_at(sfield, swell.grid.xy + in.rest, shore.flags.x > 0.5);
        let w = ocean_weight(sb, sh.sample.x);
        if (w < 1.0) {
            let sf = swell_frame(swell_at(sb, in.rest, footprint, sh));
            wave_grad = wave_grad + (1.0 - w) * sf.xy;
            foam = foam + (1.0 - w) * crest_foam(sf.z, swell.b[sb].header.z, swell.b[sb].header.w);
            if (sfield >= 0) {
                foam = foam + (1.0 - w) * breaker_foam(sf.w) * (1.0 - swash_w);
            }
        }
        // ---- FFT ocean (ADR-1969): its slope, Jacobian foam and the detail its faded bands lost ----
        if (w > 0.0) {
            let fr = ocean_frame(in.rest, footprint);
            wave_grad = wave_grad + w * fr.xy;
            if (ocean.header.w > 0.5 || ocean.shore.z > 0.5) {
                // Lingering foam and the whitecap rescale (ADR-2843), both opt-in.
                foam = foam + w * ocean_foam_extra(fr, in.rest, footprint);
            } else {
                foam = foam + w * crest_foam(fr.z, ocean.header.y, ocean.header.z);
            }
            ocean_lost = w * fr.w;
        }
    }
    // ---- World displacement (ADR-16462): the shared field's slope; the lift deepens the shore ----
    var world_h = 0.0;
    if (frame.world_head.x > 0u) {
        let wf = world_field(s.xz);
        world_h = wf.x;
        wave_grad = wave_grad + wf.yz;
    }
    // ---- Shore (spec 87): the foam band along the baked shoreline ----
    if (sfield >= 0) {
        let bed = shore_sample(sfield, s.xz);
        let depth = shore_depth(sfield, sb, bed.x, in, world_h);
        if (bed.x < SHORE_DEEP * 0.5 && depth > 0.0) {
            // Wet: the distance is at least 0 (depth and distance cross zero up to half a
            // texel apart). Inside an active swash strip, base shore foam hands over smoothly.
            foam = foam + shore_foam(max(bed.y, 0.0), body.wet.y) * (1.0 - swash_w);
        }
    }
    let suspended = 0.0; // @shallow-column
    // @shallow-carry

    // ---- Ripples: two flow-map layers, plus a coarse pair on High and Ultra ----
    // They run in the flow's frame (along, across), stretched along moving water into streaks.
    let tangent = vec2<f32>(in.right.y, -in.right.x);
    let local_flow = vec2<f32>(dot(flow, tangent), dot(flow, in.right));
    let stretch = mix(1.0, 0.4, smoothstep(0.05, 0.8, length(local_flow)));
    let squash = vec2<f32>(stretch, 1.0);
    let base = in.ripple * squash / tile;
    let fa = local_flow * squash * (frame.flow.x * frame.flow.w) / tile;
    let fb = local_flow * squash * (frame.flow.y * frame.flow.w) / tile;
    let ra = decode_ripple(textureSample(ripple_tex, ripple_samp, base - fa + frame.scroll.xy));
    let rb = decode_ripple(textureSample(ripple_tex, ripple_samp, base - fb + frame.scroll.zw + vec2<f32>(0.37, 0.61)));
    let wa = frame.flow.z;
    var local_slope = ra.slope * wa + rb.slope * (1.0 - wa);
    var variance = ra.variance * wa + rb.variance * (1.0 - wa);
    let static_noise = textureSample(ripple_tex, ripple_samp, s.xz / (tile * 1.7) + vec2<f32>(0.19, 0.83)).a;
    let fine_noise = textureSample(ripple_tex, ripple_samp, s.xz / (tile * 0.31) + vec2<f32>(0.53, 0.29)).a;
    if (body.tier.x > 1.5) {
        let ctile = tile * 4.0;
        let cbase = in.ripple * squash / ctile;
        let ca = local_flow * squash * (frame.coarse.x * frame.coarse.z) / ctile;
        let cb = local_flow * squash * (fract(frame.coarse.x + 0.5) * frame.coarse.z) / ctile;
        let rc0 = decode_ripple(textureSample(ripple_tex, ripple_samp, cbase - ca + 0.5 * frame.scroll.zw + vec2<f32>(0.11, 0.23)));
        let rc1 = decode_ripple(textureSample(ripple_tex, ripple_samp, cbase - cb + 0.5 * frame.scroll.xy + vec2<f32>(0.71, 0.05)));
        let cw = frame.coarse.y;
        local_slope = local_slope + 0.6 * (rc0.slope * cw + rc1.slope * (1.0 - cw));
        variance = variance + 0.36 * (rc0.variance * cw + rc1.variance * (1.0 - cw));
        // Two more scales (ADR-1450): a broad swell (about 9 tiles, nearly static) that breaks the
        // repeat of the main layers, and a fine capillary layer (0.37 tile) advected with the flow.
        let swell = decode_ripple(textureSample(ripple_tex, ripple_samp, in.ripple * squash / (tile * 9.0) - local_flow * squash * (frame.coarse.x * frame.coarse.z) / (tile * 9.0) + vec2<f32>(0.43, 0.77)));
        let capill = decode_ripple(textureSample(ripple_tex, ripple_samp, base * 2.7 - fa * 2.7 + frame.scroll.zw * 1.9 + vec2<f32>(0.29, 0.61)));
        local_slope = local_slope + 0.45 * swell.slope + 0.25 * capill.slope;
        variance = variance + 0.2 * swell.variance + 0.06 * capill.variance;
    }
    // Back to world slopes (chain rule through the stretch); faster water is choppier.
    let chop = body.surface.x * (1.0 + 0.4 * min(speed, 2.0));
    local_slope = local_slope * squash;
    var slope = (local_slope.x * tangent + local_slope.y * in.right) * chop + wave_grad;
    // Additive contact sprite. The branch is skipped when z is 0, so the slope bits stay as they were.
    if (frame.fog_outdoor.z > 0.5) {
        let half = max(frame.fog_outdoor.w, 1.0);
        let uv = (s.xz - frame.eye.xz) / (half * 2.0) + vec2<f32>(0.5);
        if (uv.x >= 0.0 && uv.y >= 0.0 && uv.x < 1.0 && uv.y < 1.0) {
            let dims = vec2<f32>(textureDimensions(contact_tex));
            let cs = textureLoad(contact_tex, vec2<i32>(uv * dims), 0).xy;
            if (cs.x != 0.0 || cs.y != 0.0) {
                slope = slope + cs;
            }
        }
    }
    variance = variance * chop * chop + ocean_lost;
    // ---- The side the eye is on, and the surface's own slope under the ripples (ADR-17421) ----
    // A mesh carries its slope in the triangle normal, a ribbon in the grade; a level body has neither.
    let beneath = eye_beneath(in.half_width, to_eye, base_n, front_face);
    let gradient = ribbon_gradient(in.right, in.grade);
    let tilt = select(gradient_toward_eye(gradient, v), gradient, beneath);
    let n_tilt = normalize(vec3<f32>(-tilt.x, 1.0, -tilt.y));
    let n_rest = select(n_tilt, base_n, mesh);
    var n = normalize(vec3<f32>(-slope.x - tilt.x, 1.0, -slope.y - tilt.y));
    if (mesh) {
        // Project world X onto the face. Use Z when the face is nearly perpendicular to X.
        let axis = select(vec3<f32>(1., 0., 0.), vec3<f32>(0., 0., 1.), abs(base_n.x) > 0.9);
        let u = normalize(axis - base_n * dot(axis, base_n));
        n = normalize(base_n - slope.x * u - slope.y * cross(u, base_n));
    }

    // ---- What the scene holds at this pixel ----
    let d_scene = textureLoad(depth_tex, px, 0);
    let sky_px = d_scene >= 1.0;
    var p = world_at(uv, d_scene);
    if (sky_px) {
        p = s - v * 1.0e5;
    }
    let lin_s = linear_depth(in.clip.z);
    let lin_p = select(linear_depth(d_scene), 1.0e9, sky_px);
    let in_front = lin_p < lin_s - 0.005;
    let half_w = in.half_width;
    let ribbon = half_w < PLANE_HALF_WIDTH;
    let lateral_p = in.lateral + dot(p.xz - s.xz, in.right);
    let on_water = abs(in.lateral) <= half_w;

    // ---- Lava (ADR-14606, ADR-16606): opaque, self-lit, drawn from both sides. The colour
    // pass stays read-only; `fs_lava_depth` writes scene depth after this pass. ----
    if (body.lava_emit.w > 0.0) {
        if (in_front || !on_water) {
            discard;
        }
        let lava_out = lava_surface(body, s, in.flow, dist_s, in.lateral, half_w);
        if (frame.fog_params.w > 0.5 || frame.fog_outdoor.x > 0.5 || frame.fog_outdoor.y > 0.5) {
            let fog = water_surface_fog(s, eye, uv, dist_s);
            let a = lava_out.a;
            let unpremult = lava_out.rgb / max(a, 1.0e-4);
            return vec4<f32>((unpremult * fog.a + fog.rgb) * a, a);
        }
        return lava_out;
    }

    let to_sun = frame.sun_dir.xyz;
    let sun_e = frame.sun_dir.w;
    let amb_e = frame.sun_color.w;
    let sun_rgb = frame.sun_color.rgb;

    // ---- Wet banks: the scene stands in front of the surface, or lies beside a ribbon ----
    if (in_front || !on_water) {
        // Height over the water: over the lower of the level through `s` and the local slope, so
        // what stands in the water between the eye and a rising ribbon is not read as submerged.
        let h = p.y - min(s.y, surface_over(s, gradient, p.xz));
        let wet_h = body.wet.x * (0.6 + 0.8 * static_noise);
        var near_water = 1.0;
        if (ribbon) {
            // A gradient from the waterline outward, with a ragged border (no plateau, no kerb).
            let out_d = max(abs(lateral_p) - half_w, 0.0) / max(body.wet.y, 0.05);
            let fall = 1.0 - smoothstep(0.0, 1.0, out_d + 0.35 * (static_noise - 0.5));
            near_water = fall * fall;
        } else {
            let reach = body.wet.y + body.wet.x / max(v.y, 0.05);
            near_water = 1.0 - smoothstep(0.7 * reach, reach, length(p.xz - s.xz));
        }
        // The film thins from a third of the wet height up (not from the waterline itself, which left
        // the first centimetres above the water nearly dry). Hands over to the swash wetness mask
        // inside an active swash strip (ADR-16528).
        let swash_w_p = swash_strip_weight(p.xz);
        let wet = (1.0 - smoothstep(0.35 * wet_h, wet_h, h)) * near_water * select(1.0, 0.0, sky_px) * (1.0 - swash_w_p);
        if (wet <= 0.002 || select(eye.y < s.y, beneath, ribbon)) {
            discard;
        }
        // A wet film reflects a little sky at grazing angles.
        // The sheen fades with the wetness, so the band's outer edge carries no sky-colored line.
        let sheen = fresnel(abs(dot(v, vec3<f32>(0.0, 1.0, 0.0))), WATER_F0) * sky(reflect(-v, vec3<f32>(0.0, 1.0, 0.0)));
        var wet_scale = 1.0;
        if (frame.fog_params.w > 0.5 || frame.fog_outdoor.x > 0.5 || frame.fog_outdoor.y > 0.5) {
            wet_scale = water_surface_fog(p, eye, uv, length(eye - p)).a;
        }
        return finish(sheen * 0.25 * wet / max(body.wet.z, 0.05), wet * body.wet.z * 0.9 * wet_scale);
    }
    if (beneath) {
        // Seen from below: not drawn with the underwater view off (ADR-1399 known issue), else
        // the underside of the surface (ADR-2342).
        if (frame.misc.w < 0.5) {
            discard;
        }
        return underside(body, suspended, n, v, s, eye_depth_under(sb, half_w, s, gradient), d_scene, uv);
    }

    // ---- The water itself ----
    let cos_v = clamp(dot(n, v), 1.0e-3, 1.0);
    let cos_t = sqrt(max(1.0 - (1.0 - cos_v * cos_v) / (WATER_IOR * WATER_IOR), 0.0));
    // Depth of the bed under the higher of the level through `s` and the local slope: seen from
    // downhill the bed behind a ribbon stands above `s` and still lies under the water over it.
    let depth_v = max(max(s.y, surface_over(s, gradient, p.xz)) - p.y, 0.0);
    // Soft shoreline: fade by depth over 12 cm and, on a ribbon, by the distance to the bank.
    var shore = smoothstep(0.0, 0.12, depth_v);
    var bank = 1.0;
    if (ribbon) {
        bank = 1.0 - smoothstep(half_w - 0.18, half_w, abs(in.lateral) + 0.06 * (static_noise - 0.5));
        shore = shore * (0.15 + 0.85 * bank);
    }
    // Reflections use a calmer normal than the shading normal: a small stream is not a mirror up close.
    // From 40 m to 150 m the calming fades out (and where the ripples are below the pixel the normal is
    // already an average), so a distant stream still shimmers.
    let calm_off = max(clamp(4.0 * variance, 0.0, 1.0), smoothstep(40.0, 150.0, dist_s));
    let n_refl = normalize(mix(n_rest, n, mix(0.55, 1.0, calm_off)));
    let cos_r = clamp(dot(n_refl, v), 1.0e-3, 1.0);
    let f = fresnel(cos_r, WATER_F0) * mix(1.0, 0.7, clamp(body.scatter.w * 2.0 + 4.0 * variance, 0.0, 1.0));
    var refl_dir = reflect(-v, n_refl);
    refl_dir.y = max(abs(refl_dir.y), 0.02);
    refl_dir = normalize(refl_dir);

    // The body's own tier picks its path (ADR-14609): the composite of High and Ultra, or on Low
    // the blend, with the one-tap refraction when the body asks for it.
    let composite = frame.mode.x > 0.5 && body.tier.x > 1.5;
    let one_tap = frame.mode.x > 0.5 && body.tier.x > 0.5 && body.tier.x < 1.5;
    let sun_vis = select(1.0, sun_visibility(s + vec3<f32>(0.0, 0.02, 0.0), to_sun, body.tier.z), composite);

    // Reflection: screen-space hit, else the sky the frame shows in that direction, else the
    // analytic sky.
    var refl = sky(refl_dir);
    var hit_uv = vec2<f32>(0.0);
    var hit_w = 0.0;
    var sky_uv = vec2<f32>(0.0);
    var sky_w = 0.0;
    if (composite) {
        let hit = trace_reflection(s, refl_dir, dist_s, body.tier.y);
        hit_uv = hit.uv;
        hit_w = hit.weight;
        let sky_hit = sky_on_screen(refl_dir);
        sky_uv = sky_hit.uv;
        sky_w = sky_hit.weight;
    }
    // Roughness-aware: a 4-tap cross blur whose radius grows with the roughness and the lost ripple
    // detail, then a pull toward the mean sky so mirror-sharp contrast does not read as chrome.
    let blur = clamp(sqrt(body.scatter.w * body.scatter.w + 2.0 * variance) * 0.9, 0.0, 0.6);
    let br = (0.004 + 0.03 * blur) * vec2<f32>(1.0, frame.screen.x * frame.screen.w);
    let sky_seen = 0.4 * textureSampleLevel(scene_tex, clamp_samp, sky_uv, 0.0).rgb
        + 0.15 * (textureSampleLevel(scene_tex, clamp_samp, sky_uv + vec2<f32>(br.x, 0.0), 0.0).rgb
        + textureSampleLevel(scene_tex, clamp_samp, sky_uv - vec2<f32>(br.x, 0.0), 0.0).rgb
        + textureSampleLevel(scene_tex, clamp_samp, sky_uv + vec2<f32>(0.0, br.y), 0.0).rgb
        + textureSampleLevel(scene_tex, clamp_samp, sky_uv - vec2<f32>(0.0, br.y), 0.0).rgb);
    let hit_seen = 0.4 * textureSampleLevel(scene_tex, clamp_samp, hit_uv, 0.0).rgb
        + 0.15 * (textureSampleLevel(scene_tex, clamp_samp, hit_uv + vec2<f32>(br.x, 0.0), 0.0).rgb
        + textureSampleLevel(scene_tex, clamp_samp, hit_uv - vec2<f32>(br.x, 0.0), 0.0).rgb
        + textureSampleLevel(scene_tex, clamp_samp, hit_uv + vec2<f32>(0.0, br.y), 0.0).rgb
        + textureSampleLevel(scene_tex, clamp_samp, hit_uv - vec2<f32>(0.0, br.y), 0.0).rgb);
    // Planar reflection (ADR-14835, ADR-15932): a body matching the mirrored plane samples the
    // planar reflection with wave-normal perturbation. By default (`planar_misc.x <= 1.5`) valid
    // SSR hits blend smoothly over the planar reflection while planar supplies off-screen and
    // screen-edge reflections; `planar_misc.x > 1.5` lets planar replace SSR directly.
    if (frame.planar_misc.x > 0.5 && ((u32(frame.planar_misc.w + 0.5) >> sb) & 1u) == 1u) {
        let fade_by_plane = ribbon || swell.b[sb].level.y <= 0.5;
        let planar = planar_reflection(s, n_refl, fade_by_plane);
        if (frame.planar_misc.x > 1.5) {
            refl = mix(refl, sky_seen, sky_w);
            refl = mix(refl, hit_seen, hit_w);
            refl = mix(refl, planar.rgb, planar.a);
        } else {
            let offscreen = mix(mix(refl, sky_seen, sky_w), planar.rgb, planar.a);
            refl = mix(offscreen, hit_seen, hit_w);
        }
    } else {
        refl = mix(refl, sky_seen, sky_w);
        refl = mix(refl, hit_seen, hit_w);
    }
    refl = mix(refl, mix(frame.sky_horizon.rgb, frame.sky_zenith.rgb, 0.35), 0.5 * blur);

    // Refraction: the bed where the Snell-refracted view ray meets it (bed taken as locally flat),
    // unless the scene there is in front of the surface.
    var bed_uv = uv;
    var bed_depth = depth_v;
    if (composite) {
        let t_dir = refract(-v, n, 1.0 / WATER_IOR);
        let bed_point = s + t_dir * (depth_v / max(-t_dir.y, 0.2));
        let q = project(bed_point);
        if (q.w != 0.0 && on_screen(q.xy)) {
            let cand = mix(uv, q.xy, body.surface.z);
            let cd = textureLoad(depth_tex, texel_of(cand), 0);
            if (linear_depth(cd) > lin_s) {
                bed_uv = cand;
                let bp = select(world_at(cand, cd), s - v * 1.0e5, cd >= 1.0);
                bed_depth = max(max(s.y, surface_over(s, gradient, bp.xz)) - bp.y, 0.0);
            }
        }
    }
    var bed = textureSampleLevel(scene_tex, clamp_samp, bed_uv, 0.0).rgb;
    // The Low tier's one-tap refraction (ADR-14609; GPU Gems 2 ch. 19): the scene copy read once
    // at an offset, the ripples' share of the Snell bend to a flat bed at this pixel's depth (zero
    // on a surface without ripples). No march and no fix-up of the bed's depth; one depth load masks out an
    // offset that lands on something in front of the surface, so nothing in front refracts.
    var bed_shift = vec3<f32>(0.0);
    if (one_tap) {
        let t_n = refract(-v, n, 1.0 / WATER_IOR);
        let t_0 = refract(-v, n_tilt, 1.0 / WATER_IOR);
        let q_n = project(s + t_n * (depth_v / max(-t_n.y, 0.2)));
        let q_0 = project(s + t_0 * (depth_v / max(-t_0.y, 0.2)));
        let cand = uv + body.surface.z * (q_n.xy - q_0.xy);
        if (q_n.w != 0.0 && q_0.w != 0.0 && on_screen(cand)) {
            let cd = textureLoad(depth_tex, texel_of(cand), 0);
            if (linear_depth(cd) > lin_s) {
                bed_shift = textureSampleLevel(scene_tex, clamp_samp, cand, 0.0).rgb - bed;
            }
        }
    }
    if (composite) {
        let bed_xz = s.xz - v.xz * (bed_depth / max(v.y, 0.2));
        if (body.caustic.x > 0.0) {
            // The tile pass's pattern (ADR-2432, ADR-15783), carried by the flow like the ripples.
            let ctile = max(body.surface.y, 0.1) * max(body.caustic.y, 0.1);
            let shift = -flow * (frame.flow.x * frame.flow.w) / ctile;
            let bed_p = vec3<f32>(bed_xz.x, s.y - bed_depth, bed_xz.y);
            let slot_u = min(in.body, 15u);
            if (frame.extra_origin.w > 0.5) {
                let sun_lit_rgb = sun_rgb * (sun_e * max(to_sun.y, 0.0) * sun_vis);
                bed = bed * caustic_receiver_with_extra(bed_p, s.y, shift, body, slot_u, dist_s, sun_vis, sun_e, amb_e, sun_lit_rgb);
            } else {
                let sun_share = sun_vis * clamp(to_sun.y * 2.0, 0.0, 1.0) * sun_e / max(sun_e + amb_e, 1.0e-4);
                bed = bed * caustic_receiver(bed_p, s.y, shift, body, slot_u, dist_s, sun_share);
            }
        } else {
            var gain_c = caustic_gain(bed_xz, flow, tile, dist_s, bed_depth, to_sun, sun_vis * min(chop, 1.0), sun_e, amb_e);
            if (frame.extra_origin.w > 0.5) {
                let up = vec3<f32>(0.0, 1.0, 0.0);
                var ex_e = 0.0;
                for (var li = 0u; li < 3u; li = li + 1u) {
                    let row = frame.extra_dir[2u * li];
                    if (row.w < 0.5) {
                        continue;
                    }
                    let l = -normalize(row.xyz);
                    if (l.y < 0.02) {
                        continue;
                    }
                    let colour = frame.extra_dir[2u * li + 1u];
                    let vis = water_extra_light_vis(colour.w, s + vec3<f32>(0.0, 0.02, 0.0), up, l);
                    let lum = dot(colour.rgb, vec3<f32>(0.2126, 0.7152, 0.0722));
                    ex_e = ex_e + lum * l.y * vis;
                }
                if (ex_e > 0.0) {
                    let ex_gain = caustic_gain(bed_xz, flow, tile, dist_s, bed_depth, vec3<f32>(0.0, 1.0, 0.0), min(chop, 1.0), ex_e, sun_e + amb_e);
                    gain_c = max(gain_c + (ex_gain - 1.0), 0.0);
                }
            }
            bed = bed * gain_c;
        }
    }

    // Beer-Lambert along the view path through the water plus the light's way down.
    let path = min(bed_depth / max(cos_t, 0.2) + bed_depth, 1.0e4);
    let sigma_t = column_extinction(body, suspended);
    let trans = exp(-sigma_t * path);
    // The extra directional lights (ADR-10495): glint and light into the water, shadowed through
    // the frame's tiles. Nothing (and no change to the sum) while no slot is lit.
    let rough = body.scatter.w;
    let a2 = clamp(rough * rough * rough * rough + 2.0 * variance, 1.0e-5, 1.0);
    let extra = water_extra_lights(s, n, v, cos_v, a2, body.wet.w);
    var light_in = (sun_e * max(to_sun.y, 0.0) * sun_vis * sun_rgb + vec3<f32>(amb_e)) / PI;
    if (frame.extra_origin.w > 0.5) {
        light_in = light_in + extra.light_in;
    }
    let single = column_albedo(body, sigma_t, suspended);
    // Sediment tint (ADR-1450): silt-brown scattering that grows with depth and varies slowly across
    // the stream, so shallows read tan-green and the middle darker.
    let silt = clamp(0.25 + 0.3 * static_noise + 0.2 * clamp(bed_depth * 2.0, 0.0, 1.0), 0.0, 0.7);
    let scatter_rgb = mix(body.scatter.rgb, vec3<f32>(0.30, 0.24, 0.14), silt * 0.6);
    var inscatter = scatter_rgb * light_in * single * (vec3<f32>(1.0) - trans);
    // Shafts seen from above (ADR-3251, opt in): the shaft pass marched this body's water.
    if (shaft_draw.march.y > 0.5 && u32(shaft_draw.march.w) == min(in.body, 15u) && body.caustic.x > 0.0) {
        inscatter = inscatter + textureSampleLevel(shaft_tex, clamp_samp, uv, 0.0).rgb;
    }

    // Sun glint: GGX with the lost ripple detail added to the roughness (`a2` above).
    let hv = normalize(to_sun + v);
    let n_l = max(dot(n, to_sun), 0.0);
    let n_h = max(dot(n, hv), 0.0);
    let dd = n_h * n_h * (a2 - 1.0) + 1.0;
    let ggx = a2 / (PI * dd * dd);
    let g1v = 2.0 * cos_v / (cos_v + sqrt(a2 + (1.0 - a2) * cos_v * cos_v));
    let g1l = 2.0 * n_l / (n_l + sqrt(a2 + (1.0 - a2) * n_l * n_l));
    let spec = ggx * g1v * g1l * fresnel(max(dot(hv, v), 0.0), WATER_F0) / (4.0 * cos_v)
        * sun_e * sun_vis * body.wet.w;
    var glint = spec * sun_rgb * select(0.0, 1.0, n_l > 0.0);
    if (frame.extra_origin.w > 0.5) {
        glint = glint + extra.glint;
    }
    // Sub-pixel sun glitter (ADR-16306, ADR-16318): the wind-driven Cox–Munk slope distribution
    // spreads the sun's reflection into the long path, and Poisson sparks add the shimmer, added to
    // the GGX glint. Only the High and Ultra composite path draws it (the Low tier skips it), and
    // only where the body asks (strength 0, the default, draws none and leaves the output
    // byte-identical). The wind is the frame's FFT ocean's.
    if (body.glitter.x > 0.0 && body.tier.x > 1.5 && sun_e > 0.0) {
        let footprint = dist_s * 2.0 * frame.depth.z * frame.screen.w;
        let spread = glitter_unresolved_spread(ocean.wind, variance);
        let g = glitter_share(v, to_sun, n, spread);
        let share = g.x;
        let catching = glitter_catching(share, v, to_sun, n, SUN_DISC_RADIUS);
        let spark = glitter_spark(s.xz, footprint, catching, frame.eye.w, 1.0 / max(catching, 1.0e-4));
        glint = glint + share * spark * sun_rgb * sun_e * sun_vis * body.glitter.x;
    }

    // Whitewater, lit like a rough white surface. The lace look replaces only the ocean sheet;
    // the ribbon's edge line below is unchanged (ADR-16498).
    var foam_amt = clamp(foam * body.surface.w * (0.3 + 1.2 * fine_noise), 0.0, 1.0);
    if (ocean.wind.w > 0.5 && foam > 0.0) {
        foam_amt = clamp(foam_look_cover(foam, s.xz) * body.surface.w, 0.0, 1.0);
    }
    if (ribbon) {
        // A thin broken foam line where the water meets the bank.
        let edge_line = smoothstep(0.55, 1.0, 1.0 - bank) * smoothstep(0.35, 0.7, fine_noise);
        foam_amt = max(foam_amt, edge_line * 0.35 * min(body.surface.w, 1.0));
    }
    let foam_rgb = vec3<f32>(0.85) * light_in;

    // Ice along the edges and over shallow water.
    var ice = 0.0;
    if (body.ice.z > 0.5) {
        // Ice grows in from the bank and over the shallowest water; the noise roughens its border.
        var edge = 1.0 - smoothstep(body.ice.y * 0.6, body.ice.y, bed_depth);
        if (ribbon) {
            edge = max(edge, smoothstep(half_w - body.ice.x, half_w, abs(in.lateral)));
        }
        let ragged = 0.6 * static_noise + 0.4 * fine_noise - 0.5;
        ice = smoothstep(0.45, 0.55, edge + 0.8 * ragged) * (1.0 - smoothstep(0.6, 1.2, speed));
    }

    // Height fog, linear distance fog and aerial perspective on water-owned terms (ADR-15783).
    // `bed` in `scene_tex` is already fogged by the opaque/outdoor passes; fogging `refl`, `glint`,
    // `inscatter`, `foam` and `ice` keeps the total weight of `L` at 1.0 without double-fogging
    // the bed. Skipped entirely when fog is inactive so clear frames stay byte-identical.
    let fog_on = frame.fog_params.w > 0.5 || frame.fog_outdoor.x > 0.5 || frame.fog_outdoor.y > 0.5;
    var fog = vec4<f32>(0.0, 0.0, 0.0, 1.0);
    var refl_use = refl;
    var glint_use = glint;
    var inscatter_use = inscatter;
    var foam_use = foam_rgb;
    if (fog_on) {
        fog = water_surface_fog(s, eye, uv, dist_s);
        refl_use = refl * fog.a + fog.rgb;
        glint_use = glint * fog.a;
        foam_use = foam_rgb * fog.a + fog.rgb;
        if (composite) {
            inscatter_use = inscatter * fog.a + (vec3<f32>(1.0) - trans) * fog.rgb;
        } else {
            let t_mean_f = dot(trans, vec3<f32>(0.3333));
            inscatter_use = inscatter * fog.a + (1.0 - t_mean_f) * fog.rgb;
        }
    }

    var rgb: vec3<f32>;
    var alpha: f32;
    if (composite) {
        let water = f * refl_use + (1.0 - f) * (bed * trans + inscatter_use) + glint_use;
        rgb = mix(water, foam_use, foam_amt * 0.85);
        alpha = shore;
    } else {
        // Blend: the target already holds the bed; cover it by the body's opacity.
        // In blend mode (no scene copy), hand over the shallow shoreline inside an active swash strip.
        let blend_shore = shore * (1.0 - swash_w * (1.0 - smoothstep(0.15, 0.65, depth_v)));
        let t_mean = dot(trans, vec3<f32>(0.3333));
        let opacity = 1.0 - (1.0 - f) * t_mean;
        rgb = f * refl_use + (1.0 - f) * inscatter_use + glint_use;
        rgb = mix(rgb, foam_use, foam_amt * 0.85);
        alpha = mix(opacity, 1.0, foam_amt * 0.85) * blend_shore;
        rgb = rgb / max(alpha, 1.0e-3) * blend_shore;
        // One tap: the share of the target the water lets through shows the offset sample instead
        // of the straight-through bed (exactly the blend when the offset is zero).
        let through = (1.0 - f) * t_mean * (1.0 - foam_amt * 0.85) * blend_shore;
        rgb = rgb + bed_shift * (through / max(alpha, 1.0e-3));
        // A tap darker than the bed can need more darkening than the water's own light holds,
        // which leaves a negative colour that `finish` would clamp (a bright bias). Cover k of
        // the through share as well and put that share of the bed back into the colour: the
        // blended result is unchanged and the colour is non-negative. k <= 1 because the tap
        // and the water's light are non-negative, and alpha + through <= shore.
        if (one_tap && min(rgb.x, min(rgb.y, rgb.z)) < 0.0) {
            let pre = rgb * max(alpha, 1.0e-3);
            let need = max(-pre / max(through * bed, vec3<f32>(1.0e-6)), vec3<f32>(0.0));
            let k = min(max(need.x, max(need.y, need.z)), 1.0);
            alpha = alpha + k * through;
            rgb = (pre + k * through * bed) / max(alpha, 1.0e-3);
        }
    }
    if (ice > 0.0) {
        let ice_n = normalize(vec3<f32>(-0.15 * slope.x - tilt.x, 1.0, -0.15 * slope.y - tilt.y));
        // Bubbly white patches in clearer grey ice.
        let albedo = body.ice_color.rgb * (0.7 + 0.6 * fine_noise);
        var lit = albedo * (sun_e * max(dot(ice_n, to_sun), 0.0) * sun_vis * sun_rgb + vec3<f32>(amb_e)) / PI;
        if (fog_on) {
            lit = lit * fog.a + fog.rgb;
        }
        let fi = fresnel(max(dot(ice_n, v), 0.0), ICE_F0);
        let under = select(inscatter_use, bed * trans + inscatter_use, composite);
        let ice_rgb = fi * refl_use + (1.0 - fi) * mix(lit, under, body.ice.w);
        rgb = mix(rgb, ice_rgb, ice);
        alpha = max(alpha, ice * select(0.9, 1.0, composite));
    }
    // Debug views (agent `water.set { debug }`): scalar views are scaled to the horizon sky so
    // they survive the exposure.
    let view = u32(frame.misc.z);
    if (view != 0u) {
        let unit = frame.sky_horizon.g;
        if (view == 1u) {
            rgb = select((1.0 - f) * inscatter, bed * trans + inscatter, composite);
        } else if (view == 2u) {
            rgb = refl;
        } else if (view == 3u) {
            rgb = (n * 0.5 + vec3<f32>(0.5)) * unit;
        } else if (view == 4u) {
            rgb = vec3<f32>(f) * unit;
        } else {
            rgb = vec3<f32>(clamp(foam_amt, 0.0, 1.0), ice, 0.0) * unit;
        }
        alpha = 1.0;
    }
    return finish(rgb, alpha);
}

// Lightweight water-surface depth and optics pass for submerged translucent effects (ADR-15783).
// Writes hardware depth and `vec4(sigma_t.rgb, surface_transmit)` into cached viewport-sized
// targets; skipped completely when no active layer requests `LayerWaterSurface`.
@fragment
fn fs_water_surface(in: VsOut, @builtin(front_facing) front_face: bool) -> @location(0) vec4<f32> {
    let body = bodies.b[min(in.body, 15u)];
    let eye = frame.eye.xyz;
    let s = in.world;
    let mesh = body.glitter.y > 0.5; // @shallow-publish-mesh
    let base_n = base_normal(in, mesh);
    let to_eye = eye - s;
    let dist_s = max(length(to_eye), 1.0e-4);
    let v = to_eye / dist_s;
    let px = vec2<i32>(in.clip.xy);
    let d_scene = textureLoad(depth_tex, px, 0);
    let sky_px = d_scene >= 1.0;
    let lin_s = linear_depth(in.clip.z);
    let lin_p = select(linear_depth(d_scene), 1.0e9, sky_px);
    if (lin_p < lin_s - 0.005 || abs(in.lateral) > in.half_width) {
        discard;
    }
    clip_shore(in); // @shallow-publish-shore
    // The same side test and rest normal as `fs_main`.
    let beneath = eye_beneath(in.half_width, to_eye, base_n, front_face);
    let gradient = ribbon_gradient(in.right, in.grade);
    // Opaque lava blocks every particle on either side of its surface (ADR-16606).
    if (body.lava_emit.w > 0.0) {
        return vec4<f32>(100.0, 100.0, 100.0, 0.0);
    }
    let suspended = 0.0; // @shallow-publish
    let sigma_t = column_extinction(body, suspended);
    if (beneath) {
        if (frame.misc.w < 0.5) {
            discard;
        }
        // Underside Snell window: total internal reflection outside the critical angle writes 0.
        let tilt = normalize(vec3<f32>(-gradient.x, 1.0, -gradient.y));
        let n_rest = select(tilt, base_n, mesh);
        let cos_i = clamp(-dot(v, n_rest), 0.0, 1.0);
        let sin_t = WATER_IOR * sqrt(max(1.0 - cos_i * cos_i, 0.0));
        let window = 1.0 - smoothstep(0.92, 1.0, sin_t);
        let f = mix(1.0, fresnel(cos_i, WATER_F0), window);
        return vec4<f32>(sigma_t, clamp(1.0 - f, 0.0, 1.0));
    }
    let tilt = gradient_toward_eye(gradient, v);
    let n_rest = select(normalize(vec3<f32>(-tilt.x, 1.0, -tilt.y)), base_n, mesh);
    let cos_r = clamp(dot(v, n_rest), 1.0e-3, 1.0);
    let f = fresnel(cos_r, WATER_F0) * mix(1.0, 0.7, clamp(body.scatter.w * 2.0, 0.0, 1.0));
    var ice_t = 1.0;
    if (body.ice.z > 0.5) {
        let uv = in.clip.xy * frame.screen.zw;
        let p = select(world_at(uv, d_scene), s - v * 1.0e5, sky_px);
        let bed_depth = max(max(s.y, surface_over(s, gradient, p.xz)) - p.y, 0.0);
        var edge = 1.0 - smoothstep(body.ice.y * 0.6, body.ice.y, bed_depth);
        if (in.half_width < PLANE_HALF_WIDTH) {
            edge = max(edge, smoothstep(in.half_width - body.ice.x, in.half_width, abs(in.lateral)));
        }
        let ice = smoothstep(0.45, 0.55, edge);
        ice_t = mix(1.0, clamp(body.ice.w, 0.0, 1.0), ice);
    }
    return vec4<f32>(sigma_t, clamp((1.0 - f) * ice_t, 0.0, 1.0));
}

// Scene-depth of lava only (ADR-16606). No colour output and no depth sample: the pass that
// records this entry writes the scene depth after the colour pass, with a dummy depth texture
// in the group so the writable attachment is not also bound. Hardware LessEqual rejects
// fragments already behind the scene. The ribbon's nearly invisible fringe is discarded so it
// does not occlude fog. Both sides write depth.
@fragment
fn fs_lava_depth(in: VsOut) {
    let body = bodies.b[min(in.body, 15u)];
    if (body.lava_emit.w <= 0.0) {
        discard;
    }
    if (abs(in.lateral) > in.half_width) {
        discard;
    }
    // The colour pass draws nothing on dry shore, so the depth stays the bed's there.
    clip_shore(in);
    if (in.half_width < PLANE_HALF_WIDTH) {
        let alpha = 1.0 - smoothstep(in.half_width - 0.18, in.half_width, abs(in.lateral));
        if (alpha < 0.02) {
            discard;
        }
    }
}
