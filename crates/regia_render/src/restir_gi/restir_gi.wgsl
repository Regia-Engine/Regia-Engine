// SPDX-License-Identifier: MPL-2.0
// ReSTIR GI (ADR-3302, ADR-10164). Appended after ddgi_common.wgsl, ddgi_sample.wgsl,
// rt_hit_attributes.wgsl and gi_confidence.wgsl.
// Group 0 holds the compact spatio-temporal denoiser (history + lifetime-aliased scratch) and
// the history-confidence cells (ADR-16976); group 1 holds the ReSTIR GI parameters, G-buffer textures, TLAS, probe buffers and reservoirs.
// Original WGSL from Ouyang et al. 2021 (path reservoirs and Equation 11), Bitterli et al.
// 2020 (reservoir update and contribution weight), Duff et al. 2017 (orthonormal basis),
// Schied et al. 2017/2018 (SVGF moments, variance and anti-lag), and Dammertz et al. 2010
// (edge-avoiding à-trous wavelet filter).

struct DenoiseParams {
    // x = width, y = height, z = à-trous tap spacing, w = flags (1: history valid,
    // 2: store_history takes the colour from `src`, the first à-trous pass, 4: `cells` holds this
    // frame's history confidence).
    size: vec4<u32>,
    // alpha_color, alpha_moments, max_history, depth_tolerance.
    temporal: vec4<f32>,
    // normal_tolerance, sigma_depth, depth_epsilon, sigma_normal.
    edge: vec4<f32>,
    // sigma_luminance, spatial_variance_frames, variance_radius, unused.
    extra: vec4<f32>,
    // antilag_sigma, square side, squares per row, squares per column.
    antilag: vec4<f32>,
    // Word offsets into `gi_scratch`: x = src, y = dst, z = acc, w = blocks.
    offsets: vec4<u32>,
    // fast_frames (0 = off), fast_band, fast_floor, fast_restart: the short-average change
    // detector (ADR-16292).
    fast: vec4<f32>,
}

// History confidence (ADR-16976). Bound to real data only while the switch is on.
struct ConfidenceParams {
    // Frame width and height, unused.
    size: vec4<u32>,
    // Cell side in pixels, columns of cells, rows of cells, filter passes already run (the pass
    // count for every pass but the filter's own).
    grid: vec4<f32>,
    // Reprojection depth tolerance and normal cosine, confidence sensitivity, unused.
    tune: vec4<f32>,
}

// Persistent denoiser history (24 B/px, ADR-10164): f16 RGB + length, f32 moments and depth
// so sunlit luminance moments never overflow, and f16x2 octahedral previous normal.
struct DenoiseHistory {
    color_rg: vec2<f16>,
    color_b_len: vec2<f16>,
    m1: f32,
    m2: f32,
    depth: f32,
    normal_oct: vec2<f16>,
}

@group(0) @binding(0) var<uniform> dp: DenoiseParams;
@group(0) @binding(1) var<storage, read_write> gi_denoise_history: array<DenoiseHistory>;
// Phase-2 denoiser scratch aliased onto `gi_temporal` after `gi_spatial` ends (15 u32 words/px
// = 60 B/px, holding ping 3 + pong 3 + acc 6 + blocks <= 1 = <= 13 words/px). While history
// confidence is on, one more word per pixel holds 1 where the confidence is below 1, else 0.
@group(0) @binding(2) var<storage, read_write> gi_scratch: array<u32>;
// Short luminance average per pixel (ADR-16292), kept across frames. Touched only while
// `dp.fast.x > 0`; otherwise the host binds the history buffer here and allocates nothing.
@group(0) @binding(3) var<storage, read_write> gi_short_history: array<f32>;
// The confidence cells of gi_confidence.wgsl and their parameters. Touched only while the
// switch is on; otherwise the host binds the history buffer and the denoiser's parameters here.
@group(0) @binding(4) var<storage, read_write> cells: array<vec4<f32>>;
@group(0) @binding(5) var<uniform> dc: ConfidenceParams;

struct RestirParams {
    world_from_clip: mat4x4<f32>,
    // width, height, spatial taps, flags (1 history, 2 temporal, 4 periodic validation)
    size: vec4<u32>,
    // frame, validation interval, seed, material records
    cfg: vec4<u32>,
    // history cap, spatial cap, depth tolerance, normal tolerance
    tol: vec4<f32>,
    // ray offset, offset per eye metre, far, spatial radius in pixels
    ray: vec4<f32>,
    // validation relative luminance tolerance, unused
    validation: vec4<f32>,
    // eye xyz, unused
    eye: vec4<f32>,
}

struct HitMaterial {
    base_color: vec4<f32>,
    emissive: vec4<f32>,
}

struct Reservoir {
    // xyz = visible point, w = linear view depth
    visible: vec4<f32>,
    // xyz = path vertex, w = draw index + 1 (0 = the default material)
    hit: vec4<f32>,
    // octahedral visible normal xy and hit normal zw. Both are unit octahedral encodings in
    // [-1, 1], so f16 keeps every normal within the spec's tolerance (ADR-10164 packing).
    normals: vec4<f16>,
    // outgoing radiance rgb, unused w. f16 (half) holds HDR radiance to 65504, the resolve
    // clamp's ceiling, so no visible radiance is lost below that bound.
    radiance: vec4<f16>,
    // Selected material point in object space (w = 1); zero for sky samples.
    object_hit: vec4<f32>,
    // weight sum, M, contribution W, valid. Weight sum stays f32: RIS weight sums can exceed
    // the half range on a bright surface, and a widened type there would shift the estimate.
    weights: vec4<f32>,
}

// Packed reservoir stored in GPU buffers (60 B = 15 u32/f32 words, ADR-10164).
// Omits fields dead across pass boundaries: visible.w (linear depth, only read on the local
// initial sample), object_hit.w (implicit 1.0 when material_id != 0u, 0.0 for sky),
// weights.x (RIS weight_sum, dead after gi_finish) and weights.w (valid == M > 0.0).
// Contribution W stays f32; M packs beside radiance.b in f16 (exact integer through 2048).
struct PackedReservoir {
    visible_x: f32,
    visible_y: f32,
    visible_z: f32,
    material_id: u32,
    hit_x: f32,
    hit_y: f32,
    hit_z: f32,
    contribution: f32,
    object_hit_x: f32,
    object_hit_y: f32,
    object_hit_z: f32,
    visible_normal: vec2<f16>,
    hit_normal: vec2<f16>,
    radiance_rg: vec2<f16>,
    radiance_bm: vec2<f16>,
}

@group(1) @binding(0) var<uniform> rp: RestirParams;
@group(1) @binding(1) var gi_depth_tex: texture_2d<f32>;
@group(1) @binding(2) var gi_normal_tex: texture_2d<f32>;
@group(1) @binding(3) var gi_motion_tex: texture_2d<f32>;
@group(1) @binding(4) var gi_scene_depth: texture_depth_2d;
@group(1) @binding(5) var gi_tlas: acceleration_structure;
@group(1) @binding(6) var<uniform> ddgi: DdgiUniform;
@group(1) @binding(7) var<storage, read_write> ddgi_data: array<u32>;
@group(1) @binding(8) var<storage, read> gi_materials: array<HitMaterial>;
@group(1) @binding(9) var<storage, read_write> gi_previous: array<PackedReservoir>;
@group(1) @binding(10) var<storage, read_write> gi_temporal: array<PackedReservoir>;
@group(1) @binding(11) var<storage, read_write> gi_output: array<PackedReservoir>;
@group(1) @binding(12) var<storage, read_write> gi_stats: array<atomic<u32>>;
@group(1) @binding(14) var<storage, read> rt_hit_records: array<RtHitRecord>;
@group(1) @binding(15) var<storage, read> rt_hit_indices: array<u32>;
@group(1) @binding(16) var<storage, read> rt_hit_vertices: array<f32>;

const GI_PI: f32 = 3.141592653589793;
const GI_TAU: f32 = 6.283185307179586;
const GI_STAT_RAYS: u32 = 0u;
const GI_STAT_INITIAL: u32 = 1u;
const GI_STAT_SHADOW: u32 = 2u;
const GI_STAT_VISIBILITY: u32 = 3u;
const GI_STAT_TEMPORAL: u32 = 4u;
const GI_STAT_SPATIAL: u32 = 5u;
const GI_STAT_HISTORY_REJECT: u32 = 6u;
const GI_STAT_VALIDATION_REJECT: u32 = 7u;
const GI_STAT_INITIAL_HITS: u32 = 8u;
const GI_STAT_SKY_SAMPLES: u32 = 9u;
const GI_STAT_SUN_VISIBLE: u32 = 10u;
const GI_STAT_PROBE_LUM_SUM: u32 = 11u;
const GI_STAT_MOTION_REJECT: u32 = 12u;
// Written by gi_retrace only: the host holds words 13 to 15 only while the switch is on.
const GI_STAT_RETRACE: u32 = 13u;
const GI_STAT_RETRACE_SAMPLES: u32 = 14u;
const GI_STAT_RETRACE_CHANGED: u32 = 15u;
// A retraced sample counts as changed when its luminance left the stored one by more than this
// part of the larger of the two.
const GI_RETRACE_CHANGED: f32 = 0.01;
// A reused opaque hit is dropped when the surface at that world point has moved farther than
// this in world space (ADR-4001). Matches `HIT_MOTION_METRES` in `cpu.rs`.
const GI_HIT_MOTION_M: f32 = 0.05;

fn gi_count(kind: u32) {
    atomicAdd(&gi_stats[GI_STAT_RAYS], 1u);
    atomicAdd(&gi_stats[kind], 1u);
}

fn gi_pcg(v: u32) -> u32 {
    let state = v * 747796405u + 2891336453u;
    let word = ((state >> ((state >> 28u) + 4u)) ^ state) * 277803737u;
    return (word >> 22u) ^ word;
}

fn gi_seed(pixel: u32, stream: u32) -> u32 {
    return gi_pcg(pixel ^ gi_pcg(rp.cfg.x ^ gi_pcg(stream ^ gi_pcg(rp.cfg.z))));
}

// A per-pixel stream without the frame counter: the spatial tap pattern stays fixed while the
// view holds, so reselection on a held frame comes only from the new initial sample. That is
// what keeps the converged estimate inside spec 27 § 2.3's frame-to-frame bound; the initial
// sample keeps the frame in its seed (a fresh candidate every frame is the point of RIS).
fn gi_seed_static(pixel: u32, stream: u32) -> u32 {
    return gi_pcg(pixel ^ gi_pcg(stream ^ gi_pcg(rp.cfg.z)));
}

fn gi_rand(state: ptr<function, u32>) -> f32 {
    *state = gi_pcg(*state);
    return f32(*state >> 8u) * (1.0 / 16777216.0);
}

fn gi_luma(c: vec3<f32>) -> f32 {
    return max(dot(c, vec3<f32>(0.2126, 0.7152, 0.0722)), 0.0);
}

fn gi_dimensions() -> vec2<i32> {
    return vec2<i32>(i32(rp.size.x), i32(rp.size.y));
}

fn gi_inside(p: vec2<i32>) -> bool {
    let d = gi_dimensions();
    return p.x >= 0 && p.y >= 0 && p.x < d.x && p.y < d.y;
}

fn gi_index(p: vec2<i32>) -> u32 {
    return u32(p.y * gi_dimensions().x + p.x);
}

fn gi_world(p: vec2<i32>) -> vec3<f32> {
    let dims = vec2<f32>(gi_dimensions());
    let uv = (vec2<f32>(p) + vec2<f32>(0.5)) / dims;
    let raw = textureLoad(gi_scene_depth, p, 0);
    let clip = vec4<f32>(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, raw, 1.0);
    let world = rp.world_from_clip * clip;
    return world.xyz / select(world.w, 1e-6, abs(world.w) < 1e-6);
}

fn gi_surface_normal(p: vec2<i32>) -> vec3<f32> {
    let n = textureLoad(gi_normal_tex, p, 0).xyz;
    let len = length(n);
    return select(vec3<f32>(0.0, 1.0, 0.0), n / len, len > 1e-12);
}

fn gi_empty() -> Reservoir {
    return Reservoir(vec4<f32>(0.0), vec4<f32>(0.0), vec4<f16>(0.0), vec4<f16>(0.0), vec4<f32>(0.0), vec4<f32>(0.0));
}

fn gi_empty_packed() -> PackedReservoir {
    return PackedReservoir(
        0.0,
        0.0,
        0.0,
        0u,
        0.0,
        0.0,
        0.0,
        0.0,
        0.0,
        0.0,
        0.0,
        vec2<f16>(f16(0.0)),
        vec2<f16>(f16(0.0)),
        vec2<f16>(f16(0.0)),
        vec2<f16>(f16(0.0)),
    );
}

fn gi_pack_reservoir(r: Reservoir) -> PackedReservoir {
    let mat_id = select(0u, u32(r.hit.w + 0.5), r.hit.w >= 0.5);
    let rad = clamp(vec3<f32>(r.radiance.rgb), vec3<f32>(0.0), vec3<f32>(65504.0));
    let m = clamp(r.weights.y, 0.0, 65504.0);
    return PackedReservoir(
        r.visible.x,
        r.visible.y,
        r.visible.z,
        mat_id,
        r.hit.x,
        r.hit.y,
        r.hit.z,
        r.weights.z,
        r.object_hit.x,
        r.object_hit.y,
        r.object_hit.z,
        r.normals.xy,
        r.normals.zw,
        vec2<f16>(f16(rad.x), f16(rad.y)),
        vec2<f16>(f16(rad.z), f16(m)),
    );
}

fn gi_unpack_reservoir(p: PackedReservoir) -> Reservoir {
    let m = f32(p.radiance_bm.y);
    let obj_w = select(0.0, 1.0, p.material_id != 0u);
    return Reservoir(
        vec4<f32>(p.visible_x, p.visible_y, p.visible_z, 0.0),
        vec4<f32>(p.hit_x, p.hit_y, p.hit_z, f32(p.material_id)),
        vec4<f16>(p.visible_normal, p.hit_normal),
        vec4<f16>(p.radiance_rg, p.radiance_bm.x, f16(1.0)),
        vec4<f32>(p.object_hit_x, p.object_hit_y, p.object_hit_z, obj_w),
        vec4<f32>(0.0, m, p.contribution, select(0.0, 1.0, m > 0.0)),
    );
}

fn gi_update(r: ptr<function, Reservoir>, sample: Reservoir, weight: f32, count: f32, roll: f32) {
    if !(weight > 0.0 && weight <= 3.4e38 && count > 0.0 && count <= 3.4e38) {
        return;
    }
    (*r).weights.x += weight;
    (*r).weights.y += count;
    if roll * (*r).weights.x < weight {
        (*r).visible = sample.visible;
        (*r).hit = sample.hit;
        (*r).normals = sample.normals;
        (*r).radiance = sample.radiance;
        (*r).object_hit = sample.object_hit;
    }
}

fn gi_merge(r: ptr<function, Reservoir>, other: Reservoir, target_value: f32, roll: f32) {
    gi_update(r, other, max(target_value, 0.0) * other.weights.z * other.weights.y, other.weights.y, roll);
}

fn gi_finish(r: ptr<function, Reservoir>, target_value: f32, support: f32) {
    if target_value > 0.0 && target_value <= 3.4e38 && support > 0.0 && (*r).weights.x <= 3.4e38 {
        (*r).weights.z = (*r).weights.x / (support * target_value);
    } else {
        (*r).weights.z = 0.0;
    }
    (*r).weights.w = select(0.0, 1.0, (*r).weights.y > 0.0);
}

fn gi_cap(r: ptr<function, Reservoir>, cap: f32) {
    if (*r).weights.y > cap && (*r).weights.y > 0.0 {
        (*r).weights.x *= cap / (*r).weights.y;
        (*r).weights.y = cap;
    }
}

// The target function luminance at a surface point: outgoing radiance toward the point
// times the cosine-weighted diffuse pdf there (p̂ ∝ f, the integrand). With p̂ = f every
// RIS weight is p̂/pdf, the sample's own luminance, whatever its angle: a grazing sample
// (tiny pdf) can no longer dominate w_sum and explode the generalized RIS weight when it
// loses the reservoir.
fn gi_target(radiance_luma: f32, normal: vec3<f32>, surface: vec3<f32>, hit: vec3<f32>) -> f32 {
    let delta = hit - surface;
    let len = length(delta);
    if !(len > 1e-6) {
        return 0.0;
    }
    let cosine = max(dot(normal, delta / len), 0.0);
    return radiance_luma * cosine / GI_PI;
}

fn gi_cosine_direction(n: vec3<f32>, u1: f32, u2: f32) -> vec3<f32> {
    let sign_z = select(-1.0, 1.0, n.z >= 0.0);
    let a = -1.0 / (sign_z + n.z);
    let b = n.x * n.y * a;
    let tangent = vec3<f32>(1.0 + sign_z * n.x * n.x * a, sign_z * b, -sign_z * n.x);
    let bitangent = vec3<f32>(b, sign_z + n.y * n.y * a, -n.y);
    let phi = GI_TAU * u2;
    let radial = sqrt(clamp(u1, 0.0, 1.0));
    return normalize(tangent * (cos(phi) * radial) + bitangent * (sin(phi) * radial) + n * sqrt(max(1.0 - u1, 0.0)));
}

fn gi_jacobian(source: vec3<f32>, destination: vec3<f32>, sample: Reservoir) -> f32 {
    let hit_normal = ddgi_oct_decode(vec2<f32>(sample.normals.zw));
    let a = source - sample.hit.xyz;
    let b = destination - sample.hit.xyz;
    let la = length(a);
    let lb = length(b);
    if !(la > 1e-6 && lb > 1e-6 && la <= 3.4e38 && lb <= 3.4e38) {
        return 0.0;
    }
    let ca = abs(dot(hit_normal, a / la));
    let cb = abs(dot(hit_normal, b / lb));
    let denominator = ca * lb * lb;
    if denominator <= 1e-12 {
        return 0.0;
    }
    return clamp(cb * la * la / denominator, 1e-4, 1e4);
}

fn gi_any_hit(origin: vec3<f32>, direction: vec3<f32>, t_min: f32, t_max: f32) -> bool {
    if t_max <= t_min {
        return false;
    }
    gi_count(GI_STAT_VISIBILITY);
    var query: ray_query;
    rayQueryInitialize(&query, gi_tlas, RayDesc(RAY_FLAG_FORCE_OPAQUE | RAY_FLAG_TERMINATE_ON_FIRST_HIT, 0x01u, t_min, t_max, origin, direction));
    while rayQueryProceed(&query) {}
    return rayQueryGetCommittedIntersection(&query).kind != RAY_QUERY_INTERSECTION_NONE;
}

fn gi_visible(origin: vec3<f32>, normal: vec3<f32>, destination: vec3<f32>) -> bool {
    let delta = destination - origin;
    let ray_distance = length(delta);
    if ray_distance <= 4.0 * rp.ray.x {
        return true;
    }
    let offset = rp.ray.x + rp.ray.y * distance(origin, rp.eye.xyz);
    return !gi_any_hit(origin + normal * offset, delta / ray_distance, offset, max(ray_distance - 2.0 * offset, offset));
}

// Object motion of a stored opaque hit. Camera motion stays in the receiver reprojection:
// a world-space hit on a still surface does not move when only the camera does. The confirm ray
// starts `GI_HIT_MOTION_M` outside the stored point along its outward normal and returns along
// that normal, so a flat or curved surface is met head-on. A miss, a hit farther than the
// threshold, or a different instance means the surface left. Sky samples (hit.w < 0.5) stay with
// the camera test.
fn gi_hit_motion_ok(previous: Reservoir) -> bool {
    if previous.hit.w < 0.5 {
        return true;
    }
    let stored = previous.hit.xyz;
    let outward = ddgi_oct_decode(vec2<f32>(previous.normals.zw));
    let nlen = length(outward);
    if !(nlen > 0.5 && nlen < 1.5) {
        return false;
    }
    let dir = -outward;
    let origin = stored + outward * GI_HIT_MOTION_M;
    gi_count(GI_STAT_VISIBILITY);
    var query: ray_query;
    rayQueryInitialize(&query, gi_tlas, RayDesc(RAY_FLAG_FORCE_OPAQUE | RAY_FLAG_TERMINATE_ON_FIRST_HIT, 0x01u, 0.001, GI_HIT_MOTION_M * 2.0, origin, dir));
    while rayQueryProceed(&query) {}
    let intersection = rayQueryGetCommittedIntersection(&query);
    if intersection.kind == RAY_QUERY_INTERSECTION_NONE {
        return false;
    }
    let found = origin + dir * intersection.t;
    let gap = distance(found, stored);
    let same = abs(f32(intersection.instance_custom_data) - previous.hit.w) < 0.5;
    // Occupancy alone misses tangential motion of an overlapping instance. Follow the original
    // material point through the current instance transform, independently of camera motion.
    let material_point = intersection.object_to_world * previous.object_hit;
    let displacement = distance(material_point, stored);
    return gap <= GI_HIT_MOTION_M && same && displacement <= GI_HIT_MOTION_M;
}

fn gi_material(index: u32) -> HitMaterial {
    if index > 0u && index <= rp.cfg.w {
        return gi_materials[index - 1u];
    }
    return HitMaterial(vec4<f32>(0.8, 0.8, 0.8, 1.0), vec4<f32>(0.0));
}

// `shadow_stat` is the counter the sun shadow ray goes under: GI_STAT_SHADOW for a path's own
// shading, GI_STAT_RETRACE for the history-confidence retrace, which leaves the shading
// diagnostics (probe sum, sky and sun counts) to the paths.
fn gi_hit_radiance(hit: vec3<f32>, normal: vec3<f32>, outgoing: vec3<f32>, material_index: u32, shadow_stat: u32) -> vec3<f32> {
    let material = gi_material(material_index);
    let probe = ddgi_irradiance(hit, normal, outgoing);
    let diagnostics = shadow_stat == GI_STAT_SHADOW;
    if diagnostics {
        atomicAdd(&gi_stats[GI_STAT_PROBE_LUM_SUM], u32(max(gi_luma(probe.rgb), 0.0)));
    }
    // `ddgi_irradiance` returns irradiance over π; the outgoing radiance is the surface's
    // diffuse response (its base color) times that. The probe term and its no-coverage
    // fallback both carry the response, matching the forward pass's albedo × irradiance/π.
    var radiance = probe.rgb * material.base_color.rgb;
    if probe.a < 0.0 {
        if diagnostics {
            atomicAdd(&gi_stats[GI_STAT_SKY_SAMPLES], 1u);
        }
        radiance = ddgi.flat_sky.rgb * material.base_color.rgb;
    }
    let to_sun = ddgi.to_sun.xyz;
    let nol = dot(normal, to_sun);
    if ddgi.to_sun.w > 0.0 && nol > 0.0 {
        let offset = rp.ray.x + rp.ray.y * distance(hit, rp.eye.xyz);
        gi_count(shadow_stat);
        var query: ray_query;
        rayQueryInitialize(&query, gi_tlas, RayDesc(RAY_FLAG_FORCE_OPAQUE | RAY_FLAG_TERMINATE_ON_FIRST_HIT, 0x01u, offset, rp.ray.z, hit + normal * offset, to_sun));
        while rayQueryProceed(&query) {}
        let blocked = rayQueryGetCommittedIntersection(&query).kind != RAY_QUERY_INTERSECTION_NONE;
        if !blocked {
            if diagnostics {
                atomicAdd(&gi_stats[GI_STAT_SUN_VISIBLE], 1u);
            }
            radiance += ddgi.sun.rgb * material.base_color.rgb * (nol / GI_PI);
        }
    }
    radiance += material.emissive.rgb * material.emissive.w;
    return max(radiance, vec3<f32>(0.0));
}

fn gi_initial(p: vec2<i32>, rng: ptr<function, u32>) -> Reservoir {
    let visible = gi_world(p);
    let normal = gi_surface_normal(p);
    let direction = gi_cosine_direction(normal, gi_rand(rng), gi_rand(rng));
    let offset = rp.ray.x + rp.ray.y * distance(visible, rp.eye.xyz);
    let origin = visible + normal * offset;
    gi_count(GI_STAT_INITIAL);
    var query: ray_query;
    rayQueryInitialize(&query, gi_tlas, RayDesc(RAY_FLAG_FORCE_OPAQUE | RAY_FLAG_TERMINATE_ON_FIRST_HIT, 0x01u, offset, rp.ray.z, origin, direction));
    while rayQueryProceed(&query) {}
    let intersection = rayQueryGetCommittedIntersection(&query);
    if intersection.kind == RAY_QUERY_INTERSECTION_NONE {
        atomicAdd(&gi_stats[GI_STAT_SKY_SAMPLES], 1u);
        let hit = origin + direction * rp.ray.z;
        let radiance = ddgi.flat_sky.rgb;
        return Reservoir(
            vec4<f32>(visible, textureLoad(gi_depth_tex, p, 0).r),
            vec4<f32>(hit, 0.0),
            vec4<f16>(vec2<f16>(ddgi_oct_encode(normal)), vec2<f16>(ddgi_oct_encode(-direction))),
            vec4<f16>(vec3<f16>(radiance), f16(1.0)),
            vec4<f32>(0.0),
            vec4<f32>(0.0),
        );
    }
    atomicAdd(&gi_stats[GI_STAT_INITIAL_HITS], 1u);
    let hit = origin + direction * intersection.t;
    let attrs = rt_fetch_hit_attributes(
        intersection.instance_custom_data,
        intersection.primitive_index,
        intersection.barycentrics,
        intersection.object_to_world,
        intersection.world_to_object,
        direction,
    );
    let hit_normal = attrs.shading_normal;
    let radiance = gi_hit_radiance(hit, hit_normal, -direction, attrs.material_index, GI_STAT_SHADOW);
    return Reservoir(
        vec4<f32>(visible, textureLoad(gi_depth_tex, p, 0).r),
        vec4<f32>(hit, f32(intersection.instance_custom_data)),
        vec4<f16>(vec2<f16>(ddgi_oct_encode(normal)), vec2<f16>(ddgi_oct_encode(hit_normal))),
        vec4<f16>(vec3<f16>(radiance), f16(1.0)),
        vec4<f32>(intersection.world_to_object * vec4<f32>(hit, 1.0), 1.0),
        vec4<f32>(0.0),
    );
}

@compute @workgroup_size(8, 8)
fn gi_initial_temporal(@builtin(global_invocation_id) gid: vec3<u32>) {
    let p = vec2<i32>(gid.xy);
    if !gi_inside(p) {
        return;
    }
    let i = gi_index(p);
    if textureLoad(gi_scene_depth, p, 0) >= 1.0 {
        gi_temporal[i] = gi_empty_packed();
        return;
    }
    var rng = gi_seed(i, 0u);
    var result = gi_empty();
    let initial = gi_initial(p, &rng);
    gi_update(&result, initial, gi_luma(vec3<f32>(initial.radiance.rgb)), 1.0, gi_rand(&rng));

    let motion = textureLoad(gi_motion_tex, p, 0).xy * vec2<f32>(gi_dimensions());
    let previous_p = vec2<i32>(floor(vec2<f32>(p) + vec2<f32>(0.5) + motion));
    let has_history = (rp.size.w & 1u) != 0u && (rp.size.w & 2u) != 0u;
    if has_history {
        if !gi_inside(previous_p) {
            atomicAdd(&gi_stats[GI_STAT_HISTORY_REJECT], 1u);
        } else {
            let previous = gi_unpack_reservoir(gi_previous[gi_index(previous_p)]);
            let visible_normal = ddgi_oct_decode(vec2<f32>(previous.normals.xy));
            let compatible = previous.weights.w > 0.0
                && distance(previous.visible.xyz, initial.visible.xyz) <= rp.tol.z * initial.visible.w
                && dot(visible_normal, gi_surface_normal(p)) >= rp.tol.w;
            if !compatible {
                atomicAdd(&gi_stats[GI_STAT_HISTORY_REJECT], 1u);
            } else if !gi_visible(initial.visible.xyz, gi_surface_normal(p), previous.hit.xyz) {
                atomicAdd(&gi_stats[GI_STAT_HISTORY_REJECT], 1u);
            } else if !gi_hit_motion_ok(previous) {
                atomicAdd(&gi_stats[GI_STAT_HISTORY_REJECT], 1u);
                atomicAdd(&gi_stats[GI_STAT_MOTION_REJECT], 1u);
            } else {
                var accepted = true;
                if (rp.size.w & 4u) != 0u {
                    let hit_normal = ddgi_oct_decode(vec2<f32>(previous.normals.zw));
                    let outgoing = normalize(previous.visible.xyz - previous.hit.xyz);
                    let revised = gi_hit_radiance(
                        previous.hit.xyz,
                        hit_normal,
                        outgoing,
                        rt_hit_material_index(u32(previous.hit.w + 0.5)),
                        GI_STAT_SHADOW,
                    );
                    let old_luma = gi_luma(vec3<f32>(previous.radiance.rgb));
                    let new_luma = gi_luma(revised);
                    if abs(new_luma - old_luma) > rp.validation.x * max(new_luma, old_luma) {
                        atomicAdd(&gi_stats[GI_STAT_VALIDATION_REJECT], 1u);
                        accepted = false;
                    }
                }
                if accepted {
                    var history = previous;
                    gi_cap(&history, rp.tol.x);
                    let history_target = gi_target(
                        gi_luma(vec3<f32>(history.radiance.rgb)),
                        gi_surface_normal(p),
                        initial.visible.xyz,
                        history.hit.xyz,
                    );
                    gi_merge(&result, history, history_target, gi_rand(&rng));
                    atomicAdd(&gi_stats[GI_STAT_TEMPORAL], 1u);
                }
            }
        }
    }
    gi_cap(&result, rp.tol.x);
    gi_finish(
        &result,
        gi_target(
            gi_luma(vec3<f32>(result.radiance.rgb)),
            gi_surface_normal(p),
            initial.visible.xyz,
            result.hit.xyz,
        ),
        result.weights.y,
    );
    gi_temporal[i] = gi_pack_reservoir(result);
}

@compute @workgroup_size(8, 8)
fn gi_spatial(@builtin(global_invocation_id) gid: vec3<u32>) {
    let p = vec2<i32>(gid.xy);
    if !gi_inside(p) {
        return;
    }
    let i = gi_index(p);
    if textureLoad(gi_scene_depth, p, 0) >= 1.0 {
        gi_output[i] = gi_empty_packed();
        return;
    }
    var rng = gi_seed_static(i, 1u);
    var result = gi_empty();
    let visible = gi_world(p);
    let normal = gi_surface_normal(p);
    let own = gi_unpack_reservoir(gi_temporal[i]);
    gi_merge(
        &result,
        own,
        gi_target(gi_luma(vec3<f32>(own.radiance.rgb)), normal, visible, own.hit.xyz),
        gi_rand(&rng),
    );
    let linear_depth = textureLoad(gi_depth_tex, p, 0).r;
    for (var tap = 0u; tap < rp.size.z; tap++) {
        let angle = gi_rand(&rng) * GI_TAU;
        let radius = sqrt(gi_rand(&rng)) * rp.ray.w;
        let q = p + vec2<i32>(round(vec2<f32>(cos(angle), sin(angle)) * radius));
        if !gi_inside(q) || (q.x == p.x && q.y == p.y) || textureLoad(gi_scene_depth, q, 0) >= 1.0 {
            continue;
        }
        let neighbor = gi_unpack_reservoir(gi_temporal[gi_index(q)]);
        if neighbor.weights.w <= 0.0 {
            continue;
        }
        let neighbor_normal = gi_surface_normal(q);
        let neighbor_depth = textureLoad(gi_depth_tex, q, 0).r;
        let neighbor_visible = gi_world(q);
        if dot(normal, neighbor_normal) < rp.tol.w
            || abs(linear_depth - neighbor_depth) > rp.tol.z * linear_depth
            || distance(visible, neighbor_visible) > rp.tol.z * linear_depth {
            continue;
        }
        let jacobian = gi_jacobian(neighbor.visible.xyz, visible, neighbor);
        if jacobian <= 0.0 || !gi_visible(visible, normal, neighbor.hit.xyz) {
            continue;
        }
        let target_value = gi_target(
            gi_luma(vec3<f32>(neighbor.radiance.rgb)),
            normal,
            visible,
            neighbor.hit.xyz,
        ) / jacobian;
        gi_merge(&result, neighbor, target_value, gi_rand(&rng));
        atomicAdd(&gi_stats[GI_STAT_SPATIAL], 1u);
    }
    gi_cap(&result, rp.tol.y);
    // The selected path's target also carries its source-to-destination Jacobian (Ouyang et al.
    // Algorithm 4, lines 11 and 20). Using raw radiance here loses that correction and can
    // over- or under-weight every spatially reused path.
    let selected_jacobian = gi_jacobian(result.visible.xyz, visible, result);
    gi_finish(
        &result,
        gi_target(gi_luma(vec3<f32>(result.radiance.rgb)), normal, visible, result.hit.xyz) / selected_jacobian,
        result.weights.y,
    );
    gi_output[i] = gi_pack_reservoir(result);
}

// History confidence (ADR-16976, after the temporal gradients of Schied, Peters and Dachsbacher
// 2018). Per cell of `dc.grid.x` pixels, takes the final sample the previous frame kept at one
// pixel of the cell and traces it again in this frame's scene, then writes both radiances into
// section 0 of group 0's `cells` for gi_confidence.wgsl: (stored luminance or -1 for none,
// retraced luminance, pixel x, pixel y).
//
// The reservoir holds the path itself (its start and its vertex), so tracing it again draws no
// random number: it is the same ray, with the flags of the initial ray, shaded with this
// frame's probes, sun and materials. A stored sky sample is equal again when the ray still
// misses. With the sun on a sample can cost a second (shadow) ray,
// so only every other cell is traced, in a checkerboard that swaps each frame and leaves out
// the last cell of an odd cell count: the rays of a frame never pass one per cell. The cells in
// between take their neighbors' difference in the filter.
@compute @workgroup_size(8, 8)
fn gi_retrace(@builtin(global_invocation_id) gid: vec3<u32>) {
    let divisor = u32(dc.grid.x);
    if divisor == 0u {
        return;
    }
    let cols = (rp.size.x + divisor - 1u) / divisor;
    let rows = (rp.size.y + divisor - 1u) / divisor;
    let two_rays = ddgi.to_sun.w > 0.0;
    // With sun shadows each invocation owns a horizontal pair. Clear the unsampled
    // cell here so adjacent lanes trace together and only active cells fetch reservoirs.
    // A partial pair can contain just the skipped cell.
    var x = gid.x;
    if two_rays {
        x = 2u * gid.x + ((gid.y + rp.cfg.x) & 1u);
    }
    if gid.y >= rows {
        return;
    }
    if two_rays && (x ^ 1u) < cols {
        cells[gid.y * cols + (x ^ 1u)] = vec4<f32>(-1.0, 0.0, 0.0, 0.0);
    }
    if x >= cols {
        return;
    }
    let cell = gid.y * cols + x;
    if two_rays && ((cols * rows) & 1u) != 0u && cell == cols * rows - 1u {
        cells[cell] = vec4<f32>(-1.0, 0.0, 0.0, 0.0);
        return;
    }
    let pixel = confidence_retrace_pixel(vec2<u32>(x, gid.y), rp.cfg.x, divisor, rp.size.xy);
    var record = vec4<f32>(-1.0, 0.0, vec2<f32>(pixel));
    let previous = gi_unpack_reservoir(gi_previous[pixel.y * rp.size.x + pixel.x]);
    let stored = gi_luma(vec3<f32>(previous.radiance.rgb));
    if previous.weights.w > 0.0 && stored <= 65504.0 {
        let start = previous.visible.xyz;
        let offset = rp.ray.x + rp.ray.y * distance(start, rp.eye.xyz);
        let origin = start + ddgi_oct_decode(vec2<f32>(previous.normals.xy)) * offset;
        let delta = previous.hit.xyz - origin;
        let reach = length(delta);
        if reach > 1e-6 && reach <= 3.4e38 {
            let direction = delta / reach;
            gi_count(GI_STAT_RETRACE);
            var query: ray_query;
            rayQueryInitialize(&query, gi_tlas, RayDesc(RAY_FLAG_FORCE_OPAQUE | RAY_FLAG_TERMINATE_ON_FIRST_HIT, 0x01u, offset, rp.ray.z, origin, direction));
            while rayQueryProceed(&query) {}
            let intersection = rayQueryGetCommittedIntersection(&query);
            var retraced = ddgi.flat_sky.rgb;
            if intersection.kind != RAY_QUERY_INTERSECTION_NONE {
                // The same instance at the same distance is the stored vertex: it is shaded
                // where and as it was stored, so only what lights it can differ. Anything else
                // is new geometry on the path, shaded where the ray met it.
                let same = previous.hit.w >= 0.5
                    && abs(f32(intersection.instance_custom_data) - previous.hit.w) < 0.5
                    && abs(intersection.t - reach) <= max(4.0 * offset, 1e-3 * reach);
                if same {
                    retraced = gi_hit_radiance(
                        previous.hit.xyz,
                        ddgi_oct_decode(vec2<f32>(previous.normals.zw)),
                        normalize(start - previous.hit.xyz),
                        rt_hit_material_index(u32(previous.hit.w + 0.5)),
                        GI_STAT_RETRACE,
                    );
                } else {
                    let attrs = rt_fetch_hit_attributes(
                        intersection.instance_custom_data,
                        intersection.primitive_index,
                        intersection.barycentrics,
                        intersection.object_to_world,
                        intersection.world_to_object,
                        direction,
                    );
                    retraced = gi_hit_radiance(
                        origin + direction * intersection.t,
                        attrs.shading_normal,
                        -direction,
                        attrs.material_index,
                        GI_STAT_RETRACE,
                    );
                }
            }
            // The stored radiance went through the reservoir's half floats: so does this one.
            record.x = stored;
            record.y = gi_luma(vec3<f32>(vec3<f16>(min(retraced, vec3<f32>(65504.0)))));
            atomicAdd(&gi_stats[GI_STAT_RETRACE_SAMPLES], 1u);
            if abs(record.y - stored) > GI_RETRACE_CHANGED * max(record.y, stored) {
                atomicAdd(&gi_stats[GI_STAT_RETRACE_CHANGED], 1u);
            }
        }
    }
    cells[cell] = record;
}

// ---------------------------------------------------------------------------
// Phase 2: compact SVGF + à-trous denoiser sharing `gi_scratch` (aliased onto
// `gi_temporal` once Phase 1 ends) and reading G-buffer guides directly from
// textures without a per-pixel `frame_input` copy.
// ---------------------------------------------------------------------------

const DN_GRADIENT_EDGE: f32 = 0.25;
const DN_MIN_HISTORY_WEIGHT: f32 = 0.01;
const DN_LUMINANCE_EPSILON: f32 = 1e-10;
const DN_MAX_INPUT: f32 = 65504.0;
const DN_FINITE_MAX: f32 = 3.4e38;
const DN_MIN_ANTILAG_SAMPLES: u32 = 8u;

fn dn_width() -> i32 {
    return i32(dp.size.x);
}

fn dn_height() -> i32 {
    return i32(dp.size.y);
}

fn dn_on_screen(p: vec2<i32>) -> bool {
    return p.x >= 0 && p.y >= 0 && p.x < dn_width() && p.y < dn_height();
}

fn dn_pixel(p: vec2<i32>) -> u32 {
    return u32(p.y * dn_width() + p.x);
}

fn dn_has_surface(z: f32) -> bool {
    return z > 0.0 && z <= DN_FINITE_MAX;
}

fn dn_sanitize(v: f32) -> f32 {
    return select(0.0, min(v, DN_MAX_INPUT), v > 0.0 && v <= DN_FINITE_MAX);
}

fn dn_luminance(c: vec3<f32>) -> f32 {
    return 0.2126 * c.x + 0.7152 * c.y + 0.0722 * c.z;
}

fn dn_depth(p: vec2<i32>) -> f32 {
    return textureLoad(gi_depth_tex, p, 0).r;
}

fn dn_guide(p: vec2<i32>) -> vec4<f32> {
    return vec4<f32>(gi_surface_normal(p), dn_depth(p));
}

fn dn_motion(p: vec2<i32>) -> vec2<f32> {
    return textureLoad(gi_motion_tex, p, 0).xy * vec2<f32>(f32(dp.size.x), f32(dp.size.y));
}

// Two non-negative values packed as IEEE binary16 in one u32 (`x` in the low half), avoiding
// `pack2x16float` so module validation requires only `SHADER_FLOAT16` without
// `SHADER_FLOAT16_IN_FLOAT32`. Round to nearest even; above 65504 clamps; negatives store 0.
fn dn_half_bits(v: f32) -> u32 {
    let x = min(select(0.0, v, v > 0.0), DN_MAX_INPUT);
    if x < 6.103515625e-5 {
        return u32(round(x * 16777216.0));
    }
    let b = bitcast<u32>(x);
    let m = b & 0x7fffffu;
    var h = ((((b >> 23u) & 255u) - 112u) << 10u) | (m >> 13u);
    let rest = m & 0x1fffu;
    if rest > 0x1000u || (rest == 0x1000u && (h & 1u) == 1u) {
        h = h + 1u;
    }
    return h;
}

fn dn_half_value(h: u32) -> f32 {
    let e = (h >> 10u) & 31u;
    let m = f32(h & 1023u);
    if e == 0u {
        return m * (1.0 / 16777216.0);
    }
    return ldexp(1.0 + m / 1024.0, i32(e) - 15);
}

fn dn_pack_half2(v: vec2<f32>) -> u32 {
    return dn_half_bits(v.x) | (dn_half_bits(v.y) << 16u);
}

fn dn_unpack_half2(bits: u32) -> vec2<f32> {
    return vec2<f32>(dn_half_value(bits & 0xffffu), dn_half_value(bits >> 16u));
}

fn dn_read_color_var(base_off: u32, i: u32) -> vec4<f32> {
    let idx = base_off + 3u * i;
    let rg = dn_unpack_half2(gi_scratch[idx]);
    let b0 = dn_unpack_half2(gi_scratch[idx + 1u]);
    let v = bitcast<f32>(gi_scratch[idx + 2u]);
    return vec4<f32>(rg.x, rg.y, b0.x, v);
}

fn dn_write_color_var(base_off: u32, i: u32, color: vec3<f32>, variance: f32) {
    let c = clamp(color, vec3<f32>(0.0), vec3<f32>(DN_MAX_INPUT));
    let idx = base_off + 3u * i;
    gi_scratch[idx] = dn_pack_half2(c.xy);
    gi_scratch[idx + 1u] = dn_pack_half2(vec2<f32>(c.z, 0.0));
    gi_scratch[idx + 2u] = bitcast<u32>(variance);
}

fn dn_input_color(i: u32) -> vec3<f32> {
    let raw = dn_read_color_var(dp.offsets.x, i).xyz;
    return vec3<f32>(dn_sanitize(raw.x), dn_sanitize(raw.y), dn_sanitize(raw.z));
}

fn dn_read_acc_color_len(i: u32) -> vec4<f32> {
    let idx = dp.offsets.z + 6u * i;
    let rg = dn_unpack_half2(gi_scratch[idx]);
    let bl = dn_unpack_half2(gi_scratch[idx + 1u]);
    return vec4<f32>(rg.x, rg.y, bl.x, bl.y);
}

fn dn_read_acc_extra(i: u32) -> vec4<f32> {
    let idx = dp.offsets.z + 6u * i;
    return vec4<f32>(
        bitcast<f32>(gi_scratch[idx + 2u]),
        bitcast<f32>(gi_scratch[idx + 3u]),
        bitcast<f32>(gi_scratch[idx + 4u]),
        bitcast<f32>(gi_scratch[idx + 5u]),
    );
}

fn dn_write_acc(i: u32, color: vec3<f32>, len: f32, m1: f32, m2: f32, aux_x: f32, aux_y: f32) {
    let c = clamp(color, vec3<f32>(0.0), vec3<f32>(DN_MAX_INPUT));
    let l = clamp(len, 0.0, DN_MAX_INPUT);
    let idx = dp.offsets.z + 6u * i;
    gi_scratch[idx] = dn_pack_half2(c.xy);
    gi_scratch[idx + 1u] = dn_pack_half2(vec2<f32>(c.z, l));
    gi_scratch[idx + 2u] = bitcast<u32>(m1);
    gi_scratch[idx + 3u] = bitcast<u32>(m2);
    gi_scratch[idx + 4u] = bitcast<u32>(aux_x);
    gi_scratch[idx + 5u] = bitcast<u32>(aux_y);
}

fn dn_write_history(i: u32, color: vec3<f32>, len: f32, m1: f32, m2: f32, g: vec4<f32>) {
    let c = clamp(color, vec3<f32>(0.0), vec3<f32>(DN_MAX_INPUT));
    let l = clamp(len, 0.0, DN_MAX_INPUT);
    let n_oct = select(vec2<f32>(0.0), ddgi_oct_encode(g.xyz), dn_has_surface(g.w));
    gi_denoise_history[i] = DenoiseHistory(
        vec2<f16>(f16(c.x), f16(c.y)),
        vec2<f16>(f16(c.z), f16(l)),
        m1,
        m2,
        g.w,
        vec2<f16>(f16(n_oct.x), f16(n_oct.y)),
    );
}

fn dn_gradient_side(p: vec2<i32>, d: vec2<i32>, z: f32, sgn: f32) -> vec2<f32> {
    let q = p + d;
    if !dn_on_screen(q) {
        return vec2<f32>(0.0, 0.0);
    }
    let zq = dn_depth(q);
    if !dn_has_surface(zq) || abs(zq - z) > DN_GRADIENT_EDGE * z {
        return vec2<f32>(0.0, 0.0);
    }
    return vec2<f32>(sgn * (zq - z), 1.0);
}

fn dn_gradient_pick(a: vec2<f32>, b: vec2<f32>) -> f32 {
    if a.y > 0.0 && b.y > 0.0 {
        return select(b.x, a.x, abs(a.x) <= abs(b.x));
    }
    if a.y > 0.0 {
        return a.x;
    }
    if b.y > 0.0 {
        return b.x;
    }
    return 0.0;
}

fn dn_depth_gradient(p: vec2<i32>, z: f32) -> vec2<f32> {
    let gx = dn_gradient_pick(dn_gradient_side(p, vec2<i32>(1, 0), z, 1.0), dn_gradient_side(p, vec2<i32>(-1, 0), z, -1.0));
    let gy = dn_gradient_pick(dn_gradient_side(p, vec2<i32>(0, 1), z, 1.0), dn_gradient_side(p, vec2<i32>(0, -1), z, -1.0));
    return vec2<f32>(gx, gy);
}

fn dn_geometry_weight(gp: vec4<f32>, grad: vec2<f32>, gq: vec4<f32>, d: vec2<f32>) -> f32 {
    let expected = abs(grad.x * d.x + grad.y * d.y);
    let wz = exp(-abs(gq.w - gp.w) / (dp.edge.y * expected + dp.edge.z * gp.w));
    let nd = gp.x * gq.x + gp.y * gq.y + gp.z * gq.z;
    let wn = select(0.0, pow(max(nd, 1e-30), dp.edge.w), nd > 0.0);
    return wz * wn;
}

fn dn_b3(d: i32) -> f32 {
    return select(select(0.0625, 0.25, d == 1), 0.375, d == 0);
}

fn dn_gauss3(d: i32) -> f32 {
    return select(select(0.0625, 0.125, d == 1), 0.25, d == 0);
}

// What gi_confidence.wgsl reads of this module's layouts.
fn confidence_grid() -> vec4<f32> {
    return dc.grid;
}

fn confidence_frame() -> vec2<u32> {
    return dc.size.xy;
}

fn confidence_tolerance() -> vec2<f32> {
    return dc.tune.xy;
}

fn previous_guide_at(i: u32) -> vec4<f32> {
    let h = gi_denoise_history[i];
    return vec4<f32>(ddgi_oct_decode(vec2<f32>(h.normal_oct)), h.depth);
}

// The history confidence at previous-frame position `q` in pixels: `confidence_at` in
// gi_denoise.wgsl.
fn dn_confidence_at(q: vec2<f32>) -> f32 {
    if !(abs(q.x) <= DN_FINITE_MAX && abs(q.y) <= DN_FINITE_MAX) {
        return 1.0;
    }
    let px = u32(clamp(floor(q.x + 0.5), 0.0, f32(dn_width() - 1)));
    let py = u32(clamp(floor(q.y + 0.5), 0.0, f32(dn_height() - 1)));
    let divisor = max(u32(dc.grid.x), 1u);
    let cols = u32(dc.grid.y);
    let rows = u32(dc.grid.z);
    let cx = min(px / divisor, cols - 1u);
    let cy = min(py / divisor, rows - 1u);
    let section = 1u + (u32(dc.grid.w) % 2u);
    let difference = cells[section * cols * rows + cy * cols + cx].x;
    return 1.0 - clamp(dc.tune.z * difference, 0.0, 1.0);
}

// `shorten_history` in gi_denoise.wgsl.
fn dn_shorten_history(frames: f32, trust: f32) -> f32 {
    let keep = 1.0 / (1.0 + frames);
    return max(frames * (trust + (1.0 - trust) * keep), 1.0);
}

fn dn_confident() -> bool {
    return (dp.size.w & 4u) != 0u;
}

// The word after the anti-lag squares (at most one per pixel) that marks a shortened history.
fn dn_distrust_word(i: u32) -> u32 {
    return dp.offsets.w + dp.size.x * dp.size.y + i;
}

@compute @workgroup_size(8, 8)
fn gi_resolve(@builtin(global_invocation_id) gid: vec3<u32>) {
    let p = vec2<i32>(gid.xy);
    if !gi_inside(p) {
        return;
    }
    let i = gi_index(p);
    let normal = gi_surface_normal(p);
    var color = vec3<f32>(0.0);
    if textureLoad(gi_scene_depth, p, 0) < 1.0 {
        let reservoir = gi_unpack_reservoir(gi_output[i]);
        let delta = reservoir.hit.xyz - gi_world(p);
        let distance = length(delta);
        if reservoir.weights.z > 0.0 && distance > 1e-6 {
            color = vec3<f32>(reservoir.radiance.rgb) * reservoir.weights.z * (max(dot(normal, delta / distance), 0.0) / GI_PI);
        }
        // Energy guard: the probe cache is this pass's only radiance source, so a single
        // diffuse bounce through it cannot exceed the primary surface's own cache lookup by
        // more than the guard factor. Probes embedded in thin walls leak direct light into
        // the volume; a lookup at a path vertex one cell away can read that leaked light
        // while the surface lookup (biased into the open volume) reads dark. Without the
        // guard a sealed room's indirect estimate runs ~100x hot; with it the leak stays at
        // the probe tier's level. This is a deliberate practical bias (ADR-3349).
        let surface = gi_world(p);
        let probe = ddgi_irradiance(surface, normal, normalize(rp.eye.xyz - surface));
        let bound = 2.0 * gi_luma(probe.rgb);
        let luma = gi_luma(color);
        if luma > bound && luma > 0.0 {
            color *= bound / luma;
        }
    }
    color = clamp(color, vec3<f32>(0.0), vec3<f32>(DN_MAX_INPUT));
    dn_write_color_var(dp.offsets.x, i, color, 0.0);
}

@compute @workgroup_size(8, 8)
fn reproject(@builtin(global_invocation_id) gid: vec3<u32>) {
    let p = vec2<i32>(gid.xy);
    if !dn_on_screen(p) {
        return;
    }
    let i = dn_pixel(p);
    let g = dn_guide(p);
    dn_write_acc(i, vec3<f32>(0.0), 0.0, 0.0, 0.0, 0.0, 0.0);
    if !dn_has_surface(g.w) || (dp.size.w & 1u) == 0u {
        return;
    }
    let q = vec2<f32>(p) + dn_motion(p);
    let near = q.x > -2.0 && q.y > -2.0 && q.x < f32(dn_width()) + 1.0 && q.y < f32(dn_height()) + 1.0;
    if !near {
        return;
    }
    var hc = vec3<f32>(0.0);
    var hm = vec2<f32>(0.0);
    var hs = 0.0;
    var hl = 0.0;
    var ws = 0.0;
    let base = floor(q);
    let fr = q - base;
    let b = vec2<i32>(base);
    for (var k = 0; k < 4; k++) {
        let o = vec2<i32>(k & 1, k >> 1u);
        let wt = select(1.0 - fr.x, fr.x, o.x == 1) * select(1.0 - fr.y, fr.y, o.y == 1);
        let t = b + o;
        if wt <= 0.0 || !dn_on_screen(t) {
            continue;
        }
        let j = dn_pixel(t);
        let h = gi_denoise_history[j];
        let h_color = vec3<f32>(f32(h.color_rg.x), f32(h.color_rg.y), f32(h.color_b_len.x));
        let h_len = f32(h.color_b_len.y);
        let pn = ddgi_oct_decode(vec2<f32>(h.normal_oct));
        let normal_dot = pn.x * g.x + pn.y * g.y + pn.z * g.z;
        if h_len <= 0.0 || !dn_has_surface(h.depth) || abs(h.depth - g.w) > dp.temporal.w * g.w
            || normal_dot < dp.edge.x {
            continue;
        }
        hc += wt * h_color;
        hm += wt * vec2<f32>(h.m1, h.m2);
        if dp.fast.x > 0.0 {
            hs += wt * gi_short_history[j];
        }
        hl += wt * h_len;
        ws += wt;
    }
    if ws >= DN_MIN_HISTORY_WEIGHT {
        let inv = 1.0 / ws;
        dn_write_acc(i, hc * inv, hl * inv, hm.x * inv, hm.y * inv, 1.0, hs * inv);
    }
}

@compute @workgroup_size(8, 8)
fn antilag(@builtin(global_invocation_id) gid: vec3<u32>) {
    let cell = vec2<i32>(gid.xy);
    let side = i32(dp.antilag.y);
    let cols = i32(dp.antilag.z);
    let rows = i32(dp.antilag.w);
    if cell.x >= cols || cell.y >= rows {
        return;
    }
    var count = 0u;
    var sum_c = 0.0;
    var sum_cc = 0.0;
    var sum_h = 0.0;
    for (var dy = 0; dy < side; dy++) {
        for (var dx = 0; dx < side; dx++) {
            let q = cell * side + vec2<i32>(dx, dy);
            if !dn_on_screen(q) {
                continue;
            }
            let j = dn_pixel(q);
            if dn_read_acc_extra(j).z <= 0.0 || !dn_has_surface(dn_depth(q)) {
                continue;
            }
            let lc = dn_luminance(dn_input_color(j));
            sum_c += lc;
            sum_cc += lc * lc;
            sum_h += dn_luminance(dn_read_acc_color_len(j).xyz);
            count += 1u;
        }
    }
    var floor_weight = 0.0;
    if dp.antilag.x > 0.0 && count >= DN_MIN_ANTILAG_SAMPLES {
        let n = f32(count);
        let mc = sum_c / n;
        let mh = sum_h / n;
        let se = sqrt(max(sum_cc / n - mc * mc, 0.0) / n);
        let d = abs(mc - mh);
        let top = max(mc, mh);
        if d > dp.antilag.x * se && top > 0.0 {
            floor_weight = min(d / top, 1.0);
        }
    }
    gi_scratch[dp.offsets.w + u32(cell.y * cols + cell.x)] = bitcast<u32>(floor_weight);
}

@compute @workgroup_size(8, 8)
fn temporal(@builtin(global_invocation_id) gid: vec3<u32>) {
    let p = vec2<i32>(gid.xy);
    if !dn_on_screen(p) {
        return;
    }
    let i = dn_pixel(p);
    let z = dn_depth(p);
    if !dn_has_surface(z) {
        dn_write_acc(i, vec3<f32>(0.0), 0.0, 0.0, 0.0, 0.0, 0.0);
        return;
    }
    let c = dn_input_color(i);
    let l = dn_luminance(c);
    let r0 = dn_read_acc_color_len(i);
    let r1 = dn_read_acc_extra(i);
    var color = c;
    var moments = vec2<f32>(l, l * l);
    var len = 1.0;
    var trust = 1.0;
    // The short average (ADR-16292): a fast exponential average of the input luminance beside the
    // long history. A pixel with no history starts it at this frame's value.
    let fast_on = dp.fast.x > 0.0;
    let fast_alpha = 1.0 / max(dp.fast.x, 1.0);
    var short = l;
    if fast_on && r1.z > 0.0 {
        short = r1.w + (l - r1.w) * fast_alpha;
    }
    if r1.z > 0.0 {
        let side = i32(dp.antilag.y);
        let cols = i32(dp.antilag.z);
        let antilag_floor = bitcast<f32>(gi_scratch[dp.offsets.w + u32((p.y / side) * cols + p.x / side)]);
        len = min(r0.w + 1.0, dp.temporal.z);
        if antilag_floor > 0.0 {
            len = min(len, max(1.0 / antilag_floor, 1.0));
        }
        // Same test as `temporal` in gi_denoise.wgsl: cut the history where the long mean is more
        // than `fast_band` standard errors of the short mean plus `fast_floor` of the value away.
        // A history no longer than the short window has too poor a variance to set the band. A cut
        // restarts the short average too, so the next frames compare two fresh averages.
        if fast_on && r0.w >= dp.fast.x {
            let long_var = max(r1.y - r1.x * r1.x, 0.0);
            let short_se = sqrt(long_var) * sqrt(fast_alpha / (2.0 - fast_alpha));
            let scale = max(abs(short), abs(r1.x));
            if abs(short - r1.x) > dp.fast.y * short_se + dp.fast.z * scale {
                len = min(len, dp.fast.w);
                short = l;
            }
        }
        // History confidence, as `temporal` in gi_denoise.wgsl: the stored length and the frames
        // the blend weight stands for both shrink by the confidence of the cell the history came
        // from. Full confidence changes nothing, bit for bit.
        if dn_confident() {
            trust = dn_confidence_at(vec2<f32>(p) + dn_motion(p));
        }
        if trust < 1.0 {
            len = dn_shorten_history(len, trust);
        }
        var a = max(max(1.0 / len, dp.temporal.x), antilag_floor);
        var am = max(max(1.0 / len, dp.temporal.y), antilag_floor);
        if trust < 1.0 {
            a = 1.0 / dn_shorten_history(1.0 / a, trust);
            am = 1.0 / dn_shorten_history(1.0 / am, trust);
        }
        color = r0.xyz + (c - r0.xyz) * a;
        moments = vec2<f32>(r1.x + (l - r1.x) * am, r1.y + (l * l - r1.y) * am);
    }
    if fast_on {
        // `reproject` has read every previous value by now, so the new one replaces it in place.
        gi_short_history[i] = short;
    }
    if dn_confident() {
        gi_scratch[dn_distrust_word(i)] = select(0u, 1u, trust < 1.0);
    }
    let grad = dn_depth_gradient(p, z);
    dn_write_acc(i, color, len, moments.x, moments.y, grad.x, grad.y);
}

@compute @workgroup_size(8, 8)
fn variance(@builtin(global_invocation_id) gid: vec3<u32>) {
    let p = vec2<i32>(gid.xy);
    if !dn_on_screen(p) {
        return;
    }
    let i = dn_pixel(p);
    let g = dn_guide(p);
    if !dn_has_surface(g.w) {
        dn_write_color_var(dp.offsets.y, i, vec3<f32>(0.0), 0.0);
        return;
    }
    let a0 = dn_read_acc_color_len(i);
    let a1 = dn_read_acc_extra(i);
    let len = a0.w;
    let temporal_variance = max(a1.y - a1.x * a1.x, 0.0);
    if len >= dp.extra.y {
        dn_write_color_var(dp.offsets.y, i, a0.xyz, temporal_variance);
        return;
    }
    let r = i32(dp.extra.z);
    var sc = vec3<f32>(0.0);
    var s1 = 0.0;
    var s2 = 0.0;
    var sw = 0.0;
    for (var dy = -r; dy <= r; dy++) {
        for (var dx = -r; dx <= r; dx++) {
            let q = p + vec2<i32>(dx, dy);
            if !dn_on_screen(q) {
                continue;
            }
            let gq = dn_guide(q);
            if !dn_has_surface(gq.w) {
                continue;
            }
            let j = dn_pixel(q);
            let w = dn_geometry_weight(g, a1.zw, gq, vec2<f32>(f32(dx), f32(dy)));
            let c0 = dn_read_acc_color_len(j);
            let c1 = dn_read_acc_extra(j);
            sc += w * c0.xyz;
            s1 += w * c1.x;
            s2 += w * c1.y;
            sw += w;
        }
    }
    if sw <= 0.0 {
        dn_write_color_var(dp.offsets.y, i, a0.xyz, temporal_variance);
        return;
    }
    let inv = 1.0 / sw;
    let mean = s1 * inv;
    let v = max(s2 * inv - mean * mean, 0.0) * (dp.extra.y / max(len, 1.0));
    dn_write_color_var(dp.offsets.y, i, sc * inv, v);
}

@compute @workgroup_size(8, 8)
fn atrous(@builtin(global_invocation_id) gid: vec3<u32>) {
    let p = vec2<i32>(gid.xy);
    if !dn_on_screen(p) {
        return;
    }
    let i = dn_pixel(p);
    let g = dn_guide(p);
    if !dn_has_surface(g.w) {
        dn_write_color_var(dp.offsets.y, i, vec3<f32>(0.0), 0.0);
        return;
    }
    let grad = dn_read_acc_extra(i).zw;
    let center = dn_read_color_var(dp.offsets.x, i);
    // 3×3 Gaussian of the variance over the neighbours on the same surface. Where the confidence
    // shortened the history the four corners are left out and spacings of eight pixels and more
    // reuse the propagated variance, as `atrous` in gi_denoise.wgsl does (ADR-17127).
    let distrusted = dn_confident() && gi_scratch[dn_distrust_word(i)] != 0u;
    var blurred = center.w;
    if !distrusted || dp.size.z < 8u {
        var gv = 0.0;
        var gw = 0.0;
        for (var dy = -1; dy <= 1; dy++) {
            for (var dx = -1; dx <= 1; dx++) {
                if distrusted && dx != 0 && dy != 0 {
                    continue;
                }
                let q = p + vec2<i32>(dx, dy);
                if !dn_on_screen(q) {
                    continue;
                }
                let gq = dn_guide(q);
                if !dn_has_surface(gq.w) {
                    continue;
                }
                let j = dn_pixel(q);
                // Share each omitted corner's weight equally between its two axes.
                let dist = abs(dx) + abs(dy);
                let kernel = select(dn_gauss3(dist), 0.1875, distrusted && dist == 1);
                let k = kernel * dn_geometry_weight(g, grad, gq, vec2<f32>(f32(dx), f32(dy)));
                gv += k * dn_read_color_var(dp.offsets.x, j).w;
                gw += k;
            }
        }
        if gw > 0.0 {
            blurred = gv / gw;
        }
    }
    let lp = dn_luminance(center.xyz);
    let dl = dp.extra.x * sqrt(max(blurred, 0.0)) + DN_LUMINANCE_EPSILON;
    let stride = i32(dp.size.z);
    var sc = vec3<f32>(0.0);
    var sv = 0.0;
    var sw = 0.0;
    for (var dy = -2; dy <= 2; dy++) {
        for (var dx = -2; dx <= 2; dx++) {
            let q = p + vec2<i32>(dx, dy) * stride;
            if !dn_on_screen(q) {
                continue;
            }
            let gq = dn_guide(q);
            if !dn_has_surface(gq.w) {
                continue;
            }
            let j = dn_pixel(q);
            let s = dn_read_color_var(dp.offsets.x, j);
            let h = dn_b3(abs(dx)) * dn_b3(abs(dy));
            let wg = dn_geometry_weight(g, grad, gq, vec2<f32>(f32(dx * stride), f32(dy * stride)));
            let wl = exp(-abs(dn_luminance(s.xyz) - lp) / dl);
            let w = h * wg * wl;
            sc += w * s.xyz;
            sv += w * w * s.w;
            sw += w;
        }
    }
    if sw <= 0.0 {
        dn_write_color_var(dp.offsets.y, i, center.xyz, center.w);
        return;
    }
    let inv = 1.0 / sw;
    dn_write_color_var(dp.offsets.y, i, sc * inv, sv * inv * inv);
}

@compute @workgroup_size(8, 8)
fn store_history(@builtin(global_invocation_id) gid: vec3<u32>) {
    let p = vec2<i32>(gid.xy);
    if !dn_on_screen(p) {
        return;
    }
    let i = dn_pixel(p);
    let a0 = dn_read_acc_color_len(i);
    let a1 = dn_read_acc_extra(i);
    var color = a0.xyz;
    if (dp.size.w & 2u) != 0u {
        color = dn_read_color_var(dp.offsets.x, i).xyz;
    }
    dn_write_history(i, color, a0.w, a1.x, a1.y, dn_guide(p));
}

// Runs after the denoiser. `dp.offsets.x` selects its final ping/pong result in `gi_scratch`.
@compute @workgroup_size(8, 8)
fn gi_composite(@builtin(global_invocation_id) gid: vec3<u32>) {
    let p = vec2<i32>(gid.xy);
    if p.x >= i32(rp.validation.z) || p.y >= i32(rp.validation.w) {
        return;
    }
    let i = u32(p.y * i32(rp.validation.z) + p.x);
    let full_p = p * i32(rp.validation.y);
    let word = ddgi.screen.x + i * DDGI_SCREEN_WORDS;
    if textureLoad(gi_scene_depth, full_p, 0) >= 1.0 {
        for (var j = 0u; j < 6u; j++) {
            ddgi_data[word + j] = 0u;
        }
        ddgi_data[word + 6u] = bitcast<u32>(1.0e30);
        ddgi_data[word + 7u] = bitcast<u32>(0.0);
        return;
    }
    let color = clamp(dn_read_color_var(dp.offsets.x, gi_index(full_p)).rgb, vec3<f32>(0.0), vec3<f32>(65408.0));
    for (var j = 0u; j < 6u; j++) {
        ddgi_data[word + j] = ddgi_pack_rgb9e5(color);
    }
    ddgi_data[word + 6u] = bitcast<u32>(distance(gi_world(full_p), rp.eye.xyz));
    ddgi_data[word + 7u] = bitcast<u32>(1.0);
}
