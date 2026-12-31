// SPDX-License-Identifier: MPL-2.0
// Water plane: depth-based colour against the terrain height texture, shoreline foam band,
// two-ripple displacement with analytic normals, Blinn sun specular. Translucent pass,
// depth-read only (no depth write). No simulation.
//
// Shading model (ADR-1237; CPU reference and tests: `regia_terrain::water`): Schlick
// Fresnel against the sky radiance (the frame's uniform sky, the probe fallback), the view
// ray refracted by Snell's law into the water, Beer-Lambert opacity over the refracted path,
// total internal reflection seen from below, a foam band measured horizontally from the
// shoreline, and an opacity that fades in from the waterline. The constants below are
// compared with the Rust ones by `shader_constants_mirror_the_reference`.

struct Frame {
    view_proj: mat4x4<f32>,
    camera_pos_time: vec4<f32>,
    sun_dir_wetness: vec4<f32>,
    // rgb = sun colour (linear), a = illuminance_lux * exposure (pre-multiplied)
    sun_color_exposure: vec4<f32>,
    // rgb = ambient colour (linear), a = debug lod flag
    ambient_debug: vec4<f32>,
    fog_params: vec4<f32>,
    fog_color: vec4<f32>,
    light_view_proj: mat4x4<f32>,
    shadow_params: vec4<f32>,
};

struct Terrain {
    half_width: f32,
    world_width: f32,
    height_scale: f32,
    height_offset: f32,
    sample_max: vec2<f32>,
    grid_size: f32,
    root_level: f32,
    // Unread. Present so `depth` sits at the same offset as in `terrain.wgsl` (ADR-8369).
    mip_info: vec4<f32>,
    // x = half depth, y = world depth, zw = 0. On a square map x == half_width and
    // y == world_width.
    depth: vec4<f32>,
};

struct Water {
    rect_min: vec2<f32>,
    rect_size: f32,
    level: f32,
    shallow: vec4<f32>,
    deep: vec4<f32>,
    foam: vec4<f32>,
    wave_params: vec4<f32>,  // foam_width, max_depth, alpha, wave_amp
    freq_pad: vec4<f32>,     // wave_freq, refraction (1 = scene_color/scene_depth bound), contact map (1 = on), half extent (m)
};

@group(0) @binding(0) var<uniform> frame: Frame;
@group(1) @binding(0) var height_texture: texture_2d<f32>;
@group(1) @binding(2) var<uniform> terrain: Terrain;
@group(1) @binding(3) var<uniform> water: Water;
// Screen-space refraction sources (`render_offscreen`): the opaque frame before the water
// (display-linear) and its depth, read-only. 1x1 stand-ins when `freq_pad.y` is 0.
@group(1) @binding(4) var scene_color: texture_2d<f32>;
@group(1) @binding(5) var scene_depth: texture_depth_2d;
// Contact-ripple slopes (ADR-16548): rg is (dh/dx, dh/dz). Sampled only when freq_pad.z > 0.5.
// Ported from Wicked Engine (https://github.com/turanszkij/WickedEngine) commit d801e9eab2.
// The ring is procedural; the source image is not used. z stays 0 until a map is bound live.
@group(1) @binding(6) var contact_tex: texture_2d<f32>;

// Manual bilinear height lookup; see terrain.wgsl.
fn height_at(s: vec2<f32>) -> f32 {
    let dims = vec2<i32>(textureDimensions(height_texture));
    let max_s = vec2<f32>(f32(dims.x - 1), f32(dims.y - 1));
    let p = clamp(s, vec2<f32>(0.0), max_s);
    let i = vec2<i32>(floor(p));
    let f = p - vec2<f32>(i);
    let i1 = min(i + vec2<i32>(1, 1), dims - vec2<i32>(1, 1));
    let h00 = textureLoad(height_texture, i, 0).r;
    let h10 = textureLoad(height_texture, vec2<i32>(i1.x, i.y), 0).r;
    let h01 = textureLoad(height_texture, vec2<i32>(i.x, i1.y), 0).r;
    let h11 = textureLoad(height_texture, i1, 0).r;
    let a = mix(h00, h10, f.x);
    let b = mix(h01, h11, f.x);
    return mix(a, b, f.y) * terrain.height_scale + terrain.height_offset;
}

fn height_w(xz: vec2<f32>) -> f32 {
    // Square maps keep the historical expression. A rectangular map (ADR-8369) maps Z
    // through the depth lane, the same split as `terrain.wgsl` `sample_coord`.
    var s = (xz + vec2<f32>(terrain.half_width)) / terrain.world_width * terrain.sample_max;
    if (terrain.depth.y != terrain.world_width || terrain.depth.x != terrain.half_width) {
        s = (xz + vec2<f32>(terrain.half_width, terrain.depth.x)) / vec2<f32>(terrain.world_width, terrain.depth.y) * terrain.sample_max;
    }
    return height_at(s);
}

fn hash21(p: vec2<f32>) -> f32 {
    var q = fract(p * vec2<f32>(0.1031, 0.1030));
    q += dot(q, q.yx + vec2<f32>(33.33));
    return fract((q.x + q.y) * q.x);
}

fn vnoise(p: vec2<f32>) -> f32 {
    let i = floor(p);
    let f = fract(p);
    let u = f * f * (3.0 - 2.0 * f);
    let a = hash21(i);
    let b = hash21(i + vec2<f32>(1.0, 0.0));
    let c = hash21(i + vec2<f32>(0.0, 1.0));
    let d = hash21(i + vec2<f32>(1.0, 1.0));
    return mix(mix(a, b, u.x), mix(c, d, u.x), u.y);
}

// AgX display transform + the engine's default look. Mirror of `regia_render`'s
// `utils.wgsl` (`tonemap_agx_vec`, `display_look`, `DEFAULT_LOOK_*`); the test
// `terrain_display_transform_mirrors_the_renderer` keeps the copies identical.
// Provenance: Sobotka's AgX, minimal form after B. Wrensch (2023); see docs/provenance.md.
// Output is display-encoded; `display_to_linear` hands an sRGB-encoding target linear values.
// BEGIN display-transform mirror
const DEFAULT_LOOK_CONTRAST: f32 = 1.2;
const DEFAULT_LOOK_SATURATION: f32 = 1.4;

fn agx_sigmoid(x: vec3<f32>) -> vec3<f32> {
    let x2 = x * x;
    let x4 = x2 * x2;
    return 15.5 * x4 * x2 - 40.14 * x4 * x + 31.96 * x4 - 6.868 * x2 * x + 0.4298 * x2 + 0.1191 * x
        - vec3<f32>(0.00232);
}

fn tonemap_agx_vec(color: vec3<f32>) -> vec3<f32> {
    let inset = mat3x3<f32>(
        vec3<f32>(0.842479062253094, 0.0423282422610123, 0.0423756549057051),
        vec3<f32>(0.0784335999999992, 0.878468636469772, 0.0784336),
        vec3<f32>(0.0792237451477643, 0.0791661274605434, 0.879142973793104),
    );
    let outset = mat3x3<f32>(
        vec3<f32>(1.19687900512017, -0.0528968517574562, -0.0529716355144438),
        vec3<f32>(-0.0980208811401368, 1.15190312990417, -0.0980434501171241),
        vec3<f32>(-0.0990297440797205, -0.0989611768448433, 1.15107367264116),
    );
    let min_ev = -12.47393;
    let max_ev = 4.026069;
    var v = inset * max(color, vec3<f32>(1.0e-10));
    v = clamp(log2(max(v, vec3<f32>(1.0e-10))), vec3<f32>(min_ev), vec3<f32>(max_ev));
    v = (v - vec3<f32>(min_ev)) / (max_ev - min_ev);
    v = agx_sigmoid(v);
    v = outset * v;
    return clamp(v, vec3<f32>(0.0), vec3<f32>(1.0));
}

fn display_look(display: vec3<f32>, contrast: f32, saturation: f32) -> vec3<f32> {
    let v = clamp(display, vec3<f32>(0.0), vec3<f32>(1.0));
    let lo = 0.5 * pow(v * 2.0, vec3<f32>(contrast));
    let hi = vec3<f32>(1.0) - 0.5 * pow((vec3<f32>(1.0) - v) * 2.0, vec3<f32>(contrast));
    let curved = select(hi, lo, v < vec3<f32>(0.5));
    let luma = dot(curved, vec3<f32>(0.2126, 0.7152, 0.0722));
    return clamp(vec3<f32>(luma) + (curved - vec3<f32>(luma)) * saturation, vec3<f32>(0.0), vec3<f32>(1.0));
}

fn default_display_transform(color: vec3<f32>) -> vec3<f32> {
    return display_look(tonemap_agx_vec(color), DEFAULT_LOOK_CONTRAST, DEFAULT_LOOK_SATURATION);
}
// END display-transform mirror

fn display_to_linear(display: vec3<f32>) -> vec3<f32> {
    return pow(max(display, vec3<f32>(0.0)), vec3<f32>(2.2));
}

const INV_PI: f32 = 0.3183098862;
const PI: f32 = 3.14159265;

const GRID: u32 = 64u;

const WATER_IOR: f32 = 1.333;
const WATER_F0: f32 = 0.020373;
const SHORE_CUTOFF: f32 = 0.05;
const SHORE_FADE: f32 = 0.2;
const ABSORPTION_AT_MAX_DEPTH: f32 = 6.0;
const FOAM_COVERAGE: f32 = 0.8;
const MIN_SHORE_SLOPE: f32 = 0.02;

// The two ripples: wave vectors per unit `wave_frequency` (x, z), angular speeds (rad/s) and
// amplitude gains.
const WAVE_DIR_0: vec2<f32> = vec2<f32>(0.7, 0.3);
const WAVE_DIR_1: vec2<f32> = vec2<f32>(-0.78, 1.3);
const WAVE_SPEED: vec2<f32> = vec2<f32>(1.1, 0.9);
const WAVE_GAIN: vec2<f32> = vec2<f32>(1.0, 0.6);

fn wave_phases(xz: vec2<f32>, t: f32) -> vec2<f32> {
    return vec2<f32>(dot(xz, WAVE_DIR_0), dot(xz, WAVE_DIR_1)) * water.freq_pad.x + t * WAVE_SPEED;
}

// Adds the contact-ripple slope when freq_pad.z is on. Off, or a zero texel, returns `n` unchanged.
fn contact_normal(n: vec3<f32>, xz: vec2<f32>) -> vec3<f32> {
    if (water.freq_pad.z <= 0.5) {
        return n;
    }
    let half = max(water.freq_pad.w, 1.0);
    let uv = (xz - frame.camera_pos_time.xz) / (half * 2.0) + vec2<f32>(0.5);
    if (uv.x < 0.0 || uv.y < 0.0 || uv.x >= 1.0 || uv.y >= 1.0) {
        return n;
    }
    let dims = vec2<f32>(textureDimensions(contact_tex));
    let cs = textureLoad(contact_tex, vec2<i32>(uv * dims), 0).xy;
    if (cs.x == 0.0 && cs.y == 0.0) {
        return n;
    }
    let bumped = vec3<f32>(n.x - cs.x, n.y, n.z - cs.y);
    let len = length(bumped);
    if (len == 0.0) {
        return n;
    }
    return bumped / len;
}

// Analytic normal of the full rippled surface (both ripples, whatever the grid resolves).
fn ripple_normal(xz: vec2<f32>, t: f32) -> vec3<f32> {
    let slope = cos(wave_phases(xz, t)) * WAVE_GAIN * (water.freq_pad.x * water.wave_params.w);
    let dydx = slope.x * WAVE_DIR_0.x + slope.y * WAVE_DIR_1.x;
    let dydz = slope.x * WAVE_DIR_0.y + slope.y * WAVE_DIR_1.y;
    return normalize(vec3<f32>(-dydx, 1.0, -dydz));
}

fn fresnel_schlick(cos_theta: f32) -> f32 {
    let c = 1.0 - clamp(cos_theta, 0.0, 1.0);
    let c2 = c * c;
    return WATER_F0 + (1.0 - WATER_F0) * c2 * c2 * c;
}

// Cosine of the refracted angle of a ray entering the water at `cos_incident` (Snell).
fn refracted_cos(cos_incident: f32) -> f32 {
    let c = clamp(cos_incident, 0.0, 1.0);
    let sin2_t = (1.0 - c * c) / (WATER_IOR * WATER_IOR);
    return sqrt(max(1.0 - sin2_t, 0.0));
}

// Reflectance seen from inside the water at `cos_up` to the normal: total past the
// critical angle, Schlick at the air-side angle inside the window.
fn reflectance_below(cos_up: f32) -> f32 {
    let c = min(cos_up, 1.0);
    let sin2_t = WATER_IOR * WATER_IOR * (1.0 - c * c);
    if (sin2_t >= 1.0) {
        return 1.0;
    }
    return fresnel_schlick(sqrt(1.0 - sin2_t));
}

// Beer-Lambert opacity of the water body over `path` meters: 95 % of alpha at half max_depth.
fn body_opacity(path: f32) -> f32 {
    let tau = ABSORPTION_AT_MAX_DEPTH * max(path, 0.0) / max(water.wave_params.y, 0.01);
    return water.wave_params.z * (1.0 - exp(-tau));
}

fn body_color(path: f32) -> vec3<f32> {
    let t = min(max(path, 0.0) / max(water.wave_params.y, 0.01), 1.0);
    return mix(water.shallow.rgb, water.deep.rgb, t);
}

// Foam coverage `shore_distance` meters (horizontal) from the shoreline.
fn foam_cover(shore_distance: f32, mottle: f32) -> f32 {
    let band = 1.0 - smoothstep(0.0, max(water.wave_params.x, 0.05), shore_distance);
    return clamp(band * (0.55 + 0.45 * clamp(mottle, 0.0, 1.0)), 0.0, 1.0) * FOAM_COVERAGE;
}

// 0 at the cutoff where the plane stops being drawn, 1 from SHORE_FADE - SHORE_CUTOFF meters
// of depth on: the waterline has no step.
fn shore_fade(depth: f32) -> f32 {
    return smoothstep(-SHORE_CUTOFF, SHORE_FADE - SHORE_CUTOFF, depth);
}

// Bed slope (rise over run): central differences one height sample apart.
fn bed_slope(xz: vec2<f32>) -> f32 {
    let spacing = terrain.world_width / max(terrain.sample_max.x, 1.0);
    let dx = (height_w(xz + vec2<f32>(spacing, 0.0)) - height_w(xz - vec2<f32>(spacing, 0.0))) / (2.0 * spacing);
    let dz = (height_w(xz + vec2<f32>(0.0, spacing)) - height_w(xz - vec2<f32>(0.0, spacing))) / (2.0 * spacing);
    return length(vec2<f32>(dx, dz));
}

// Where the refracted view ray meets the bed: from the surface point along Snell's
// refracted direction down to `depth` meters below it (the bed taken as locally flat). A
// ripple normal turned away from the eye (grazing views) refracts about the still plane's.
fn refracted_bed_point(world: vec3<f32>, view_dir: vec3<f32>, n: vec3<f32>, depth: f32) -> vec3<f32> {
    let facing = select(vec3<f32>(0.0, 1.0, 0.0), n, dot(n, view_dir) > 0.0);
    let t = refract(-view_dir, facing, 1.0 / WATER_IOR);
    return world + t * (max(depth, 0.0) / max(-t.y, 0.05));
}

// The opaque frame seen through the surface along the refracted ray: the scene copy at the
// bed point's pixel. That pixel's straight ray meets the bed point, or the bed before it,
// unless something above the water covers it there (a rock, the shore): the scene depth is
// nearer than where that ray crosses the water plane. Then this pixel's own straight-through
// view, so nothing above the water prints in it.
fn refracted_scene(frag: vec4<f32>, bed: vec3<f32>) -> vec3<f32> {
    let dims = vec2<i32>(textureDimensions(scene_color));
    let here = clamp(vec2<i32>(frag.xy), vec2<i32>(0), dims - vec2<i32>(1));
    let straight = textureLoad(scene_color, here, 0).rgb;
    let clip = frame.view_proj * vec4<f32>(bed, 1.0);
    if (clip.w <= 1.0e-4) {
        return straight;
    }
    let ndc = clip.xy / clip.w;
    let px = vec2<i32>(floor(vec2<f32>(ndc.x * 0.5 + 0.5, 0.5 - ndc.y * 0.5) * vec2<f32>(dims)));
    if (any(px < vec2<i32>(0)) || any(px >= dims)) {
        return straight;
    }
    let eye = frame.camera_pos_time.xyz;
    let s = clamp((eye.y - water.level) / max(eye.y - bed.y, 1.0e-4), 0.0, 1.0);
    let crossing = frame.view_proj * vec4<f32>(eye + (bed - eye) * s, 1.0);
    if (textureLoad(scene_depth, px, 0) < crossing.z / max(crossing.w, 1.0e-4)) {
        return straight;
    }
    return textureLoad(scene_color, px, 0).rgb;
}

struct VOut {
    @builtin(position) position: vec4<f32>,
    @location(0) world: vec3<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vi: u32) -> VOut {
    // Two triangles per grid cell from the vertex index (no buffers).
    let cell = vi / 6u;
    let corner = vi % 6u;
    // Corners (0,0) (0,1) (1,0) (1,0) (0,1) (1,1), computed rather than read from a
    // dynamically indexed value array (ADR-026).
    let corner_uv = vec2<f32>(
        select(0.0, 1.0, corner == 2u || corner == 3u || corner == 5u),
        select(0.0, 1.0, corner == 1u || corner == 4u || corner == 5u),
    );
    let cx = cell % GRID;
    let cz = cell / GRID;
    let uv = (vec2<f32>(f32(cx), f32(cz)) + corner_uv) / f32(GRID);
    let xz = water.rect_min + uv * water.rect_size;

    // Each ripple keeps its displacement only where the grid resolves it: 1 with four
    // vertices per wavelength, 0 at two (Nyquist). An unresolved ripple aliases into a
    // coarse wobble of the whole plane against the shore.
    let cell_size = water.rect_size / f32(GRID);
    let wave_numbers = vec2<f32>(length(WAVE_DIR_0), length(WAVE_DIR_1)) * water.freq_pad.x;
    let fade = clamp(vec2<f32>(2.0) - 2.0 * cell_size * wave_numbers / PI, vec2<f32>(0.0), vec2<f32>(1.0));
    let t = frame.camera_pos_time.w;
    let y = water.level + dot(sin(wave_phases(xz, t)), WAVE_GAIN * fade) * water.wave_params.w;

    let world = vec3<f32>(xz.x, y, xz.y);
    return VOut(frame.view_proj * vec4<f32>(world, 1.0), world);
}

@fragment
fn fs_main(in: VOut) -> @location(0) vec4<f32> {
    let terrain_h = height_w(in.world.xz);
    let depth = water.level - terrain_h;
    if (depth < -SHORE_CUTOFF) {
        discard; // Water plane under dry land.
    }

    let t = frame.camera_pos_time.w;
    let n = contact_normal(ripple_normal(in.world.xz, t), in.world.xz);
    let to_eye = frame.camera_pos_time.xyz - in.world;
    let eye_distance = length(to_eye);
    let view_dir = to_eye / max(eye_distance, 1.0e-4);

    // Lighting per unit albedo: same convention as terrain.wgsl / regia_render::forward —
    // π-normalised Lambert of the exposed sun radiance plus the sky ambient, then the AgX
    // tonemap; the sRGB target encodes once on store. The sky ambient is also the radiance
    // the surface reflects (the uniform sky the terrain is lit by).
    let sun_dir = normalize(frame.sun_dir_wetness.xyz);
    let sun_radiance = frame.sun_color_exposure.rgb * frame.sun_color_exposure.a;
    let sky = frame.ambient_debug.rgb;
    let irradiance = sun_radiance * max(dot(n, sun_dir), 0.0) * INV_PI + sky;

    // `surface` is premultiplied by `coverage` (what of the pixel the water hides).
    var surface = vec3<f32>(0.0);
    var coverage = 0.0;
    var foam = 0.0;
    let above = frame.camera_pos_time.y >= water.level;
    if (above) {
        let cos_view = clamp(dot(n, view_dir), 0.0, 1.0);
        let reflectance = fresnel_schlick(cos_view);
        // The bed light crosses the water along the refracted view ray.
        let path = max(depth, 0.0) / refracted_cos(cos_view);
        let transmitted = (1.0 - reflectance) * body_opacity(path);
        // Blinn sun glint, capped so the sparkle stays inside the tonemap's working range
        // (an unbounded glint saturates large bands of the sea to flat white).
        let half_dir = normalize(view_dir + sun_dir);
        let glint = sun_radiance * INV_PI * min(pow(max(dot(n, half_dir), 0.0), 220.0), 0.5);
        surface = reflectance * sky + transmitted * body_color(path) * irradiance + glint;
        coverage = reflectance + transmitted;
        let shore_distance = max(depth, 0.0) / max(bed_slope(in.world.xz), MIN_SHORE_SLOPE);
        let mottle = vnoise(in.world.xz * 3.1 + vec2<f32>(t * 0.15, -t * 0.11));
        foam = foam_cover(shore_distance, mottle);
    } else {
        // From below: the surface mirrors the water body past the critical angle, and the eye
        // looks through the water between itself and the surface.
        let reflectance = reflectance_below(clamp(-dot(n, view_dir), 0.0, 1.0));
        coverage = reflectance + (1.0 - reflectance) * body_opacity(eye_distance);
        surface = coverage * water.deep.rgb * irradiance;
    }
    surface = (1.0 - foam) * surface + foam * water.foam.rgb * irradiance;
    coverage = (1.0 - foam) * coverage + foam;
    var lit = surface / max(coverage, 1.0e-4);

    let fp = frame.fog_params;
    if (fp.w > 3.5) {
        let uw_t = exp(-max(fp.xyz, vec3<f32>(0.0)) * max(eye_distance, 0.0));
        lit = mix(frame.fog_color.rgb, lit, uw_t);
    } else if (fp.w > 0.5 && fp.x > 0.0) {
        let fog_t = fog_amount(eye_distance, in.world.y, fp);
        lit = mix(lit, frame.fog_color.rgb, fog_t);
    }
    lit = clamp(lit, vec3<f32>(0.0), vec3<f32>(1.0e4));
    // The target is Rgba8UnormSrgb (the hardware encodes): store linear display values.
    lit = display_to_linear(default_display_transform(lit));
    let alpha = clamp(coverage * shore_fade(depth), 0.0, 1.0);

    // Screen-space refraction: what shows through is the opaque frame along the refracted
    // ray, composited here (alpha 1 overwrites). Without the scene copy, or from below, the
    // blend shows the frame straight behind. Both agree where the depth goes to zero.
    if (water.freq_pad.y > 0.5 && above) {
        let bed = refracted_bed_point(in.world, view_dir, n, depth);
        return vec4<f32>(mix(refracted_scene(in.position, bed), lit, alpha), 1.0);
    }
    return vec4<f32>(lit, alpha);
}

// Fog amount over `distance` to a point at height `world_y` (mirrors `regia_render::fog_factor`):
// exponential height fog `1 - exp(-tau)`, or the linear band `clamp((d - start) / (end - start))`
// when `1.5 < params.w < 3.5` (`FogMode::Linear`, ADR-11442 / ADR-14253).
fn fog_amount(distance: f32, world_y: f32, params: vec4<f32>) -> f32 {
    if (params.w > 1.5 && params.w < 3.5) {
        return clamp((distance - params.y) * params.x, 0.0, 1.0);
    }
    let height_density = params.x * exp(-params.y * (world_y - params.z));
    return 1.0 - exp(-max(distance, 0.0) * max(height_density, 0.0));
}

// ---- Sub-pixel sun glitter (Cox–Munk 1954 + Deliot–Belcour 2023) ----
// Mirror of `regia_terrain::water_body::glitter`: the wind-driven slope distribution spreads the
// sun's reflection into the long glitter path far off, and Poisson sparks over world-space cells
// give it the discrete shimmer near the camera. The constants and functions match the Rust side;
// the test `glitter_mirrors_the_wgsl` keeps them identical.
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
