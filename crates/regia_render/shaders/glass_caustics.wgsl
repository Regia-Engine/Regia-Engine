// SPDX-License-Identifier: MPL-2.0
// Sun caustics of thick glass (`frame/glass_caustics.rs`; sources in docs/provenance.md).
//
// Each group of glass casters is drawn from the sun into a small surface buffer (front and back
// normals and depths, and the transmittance product). For every sun cascade a group reaches:
//   1. `cs_photons` refracts one ray per surface texel through the front and the back face and
//      marches the bent ray through the cascade's opaque depth map. A ray whose glass is in
//      shadow, or which runs into the side of an opaque caster, carries nothing;
//   2. `vs_splat` / `fs_splat` add each landed ray to an irradiance target as a small Gaussian,
//      kept to the surface the ray landed on;
//   3. `fs_encode` packs that target into the caustic layer the receiver reads
//      (`lab_forward.wgsl` `sample_csm_caustics`).
// Irradiance is relative to the bare sun: 1.0 is a texel lit as if the glass were not there.

// Edge of one group's square in the surface atlas (2 × 2 groups), `CausticParams` and `Photon`
// mirror `frame/glass_caustics.rs`.
const TILE: u32 = 192u;
const TILE_F: f32 = 192.0;
const GROUPS: u32 = 4u;

struct CausticParams {
    // The cascade's light view-projection.
    cascade_vp: mat4x4<f32>,
    // Each group's sun view-projection and its inverse (orthographic: w stays 1).
    group_vp: array<mat4x4<f32>, 4>,
    group_inv: array<mat4x4<f32>, 4>,
    // x = how far sideways a bent ray is followed (m), y = metres per surface texel, z = 1 when
    // the group casts into this cascade.
    group_info: array<vec4<f32>, 4>,
    // xyz = unit direction to the sun, w = edge of the caustic layer in texels.
    to_light: vec4<f32>,
    // x = metres per opaque texel, y = cascade depth per metre, z = opaque map edge in texels,
    // w = metres per caustic texel.
    cascade: vec4<f32>,
}

struct Photon {
    // xy = landing point in caustic texels, z = cascade depth there, w = 1 when it landed.
    land: vec4<f32>,
    // rgb = irradiance the ray gives one caustic texel, relative to the bare sun.
    flux: vec4<f32>,
}

@group(0) @binding(0) var<uniform> params: CausticParams;
@group(0) @binding(1) var front_normal: texture_2d<f32>;
@group(0) @binding(2) var front_depth: texture_depth_2d;
@group(0) @binding(3) var back_normal: texture_2d<f32>;
@group(0) @binding(4) var back_depth: texture_depth_2d;
@group(0) @binding(5) var transmittance: texture_2d<f32>;
@group(0) @binding(6) var opaque_depth: texture_depth_2d;
@group(0) @binding(7) var<storage, read_write> photons_out: array<Photon>;
@group(0) @binding(8) var<storage, read> photons_in: array<Photon>;
@group(0) @binding(9) var irradiance: texture_2d<f32>;

// The cascade map's nearest opaque depth at `uv`; 1 (nothing there) outside the map.
fn opaque_at(uv: vec2<f32>) -> f32 {
    if (any(uv < vec2<f32>(0.0)) || any(uv >= vec2<f32>(1.0))) {
        return 1.0;
    }
    return textureLoad(opaque_depth, vec2<i32>(uv * params.cascade.z), 0);
}

fn schlick_pass(f0: f32, cosine: f32) -> f32 {
    return (1.0 - f0) * (1.0 - pow(1.0 - clamp(cosine, 0.0, 1.0), 5.0));
}

struct BackHit {
    normal: vec3<f32>,
    depth: f32,
    // Bilinear weight of the texels that hold a back face (0 = none).
    weight: f32,
}

// The back face at a group's clip position, from the texels that hold one.
fn back_at(origin: vec2<i32>, ndc: vec2<f32>) -> BackHit {
    let at = vec2<f32>(ndc.x * 0.5 + 0.5, 0.5 - ndc.y * 0.5) * TILE_F - vec2<f32>(0.5);
    let base = floor(at);
    let f = at - base;
    var normal = vec3<f32>(0.0);
    var depth = 0.0;
    var weight = 0.0;
    for (var i = 0; i < 4; i++) {
        let o = vec2<i32>(i & 1, i >> 1u);
        let p = vec2<i32>(base) + o;
        if (any(p < vec2<i32>(0)) || any(p >= vec2<i32>(i32(TILE)))) {
            continue;
        }
        let surface = textureLoad(back_normal, origin + p, 0);
        if (surface.w < 1.0) {
            continue;
        }
        let side = select(vec2<f32>(1.0) - f, f, o == vec2<i32>(1));
        let w = side.x * side.y;
        normal += surface.xyz * w;
        depth += textureLoad(back_depth, origin + p, 0) * w;
        weight += w;
    }
    if (weight <= 1e-4) {
        return BackHit(vec3<f32>(0.0), 0.0, 0.0);
    }
    return BackHit(normal, depth / weight, weight);
}

const MARCH_STEPS: i32 = 96;
const MARCH_GROWTH: f32 = 1.04;
// Sum of the growth series over `MARCH_STEPS`, in first steps.
const MARCH_SPAN: f32 = 1055.0;

// Follows a ray from `start` (cascade uv and depth) along `v` (the same per metre) to the opaque
// surface it reaches: xyz = landing uv and depth, w = 1; w = 0 when an opaque caster hides the
// rest of the ray, or nothing is hit.
fn march(start: vec3<f32>, v: vec3<f32>, reach_m: f32) -> vec4<f32> {
    let texel_m = params.cascade.x;
    let depth_per_m = params.cascade.y;
    let lateral = length(v.xy) * params.cascade.z;
    var t_max = (1.0 - start.z) / v.z;
    if (lateral * texel_m > 1e-6) {
        t_max = min(t_max, reach_m / (lateral * texel_m));
    }
    if (t_max <= 0.0) {
        return vec4<f32>(0.0);
    }
    let texels = lateral * t_max;
    var step = t_max;
    if (texels > 1.0) {
        step = max(1.0, texels / MARCH_SPAN) / lateral;
    }
    var t0 = 0.0;
    for (var i = 0; i < MARCH_STEPS; i++) {
        let t1 = min(t0 + step, t_max);
        let hit = opaque_at(start.xy + v.xy * (0.5 * (t0 + t1)));
        let z0 = start.z + v.z * t0;
        let z1 = start.z + v.z * t1;
        if (hit < 1.0 && z1 >= hit) {
            // The map only knows the surface nearest the sun: a ray already well below it has
            // gone behind that caster, where the sun's visibility cannot vouch for its light.
            let slack = depth_per_m * texel_m * (3.0 + 2.0 * lateral * (t1 - t0));
            if (z0 - hit > slack) {
                return vec4<f32>(0.0);
            }
            let z = clamp(hit, z0, z1);
            return vec4<f32>(start.xy + v.xy * ((z - start.z) / v.z), z, 1.0);
        }
        if (t1 >= t_max) {
            break;
        }
        t0 = t1;
        step *= MARCH_GROWTH;
    }
    return vec4<f32>(0.0);
}

// Distance aimed at between neighbouring rays of unbent light, in caustic texels.
const RAY_SPACING: f32 = 0.7;

// Every how many surface texels a group sends a ray into this cascade. Rays much denser than the
// caustic texels add no detail, and the half-float sum loses a little on each of the hundreds of
// small splats they pile on one texel (blending may round toward zero).
fn ray_stride(g: u32) -> u32 {
    let spacing = params.group_info[g].y / params.cascade.w;
    return u32(clamp(floor(RAY_SPACING / max(spacing, 1e-6)), 1.0, 8.0));
}

fn trace(g: u32, cell: vec2<u32>) -> Photon {
    let dead = Photon(vec4<f32>(0.0), vec4<f32>(0.0));
    let info = params.group_info[g];
    if (info.z < 0.5) {
        return dead;
    }
    let stride = ray_stride(g);
    if (any(cell % vec2<u32>(stride) != vec2<u32>(stride / 2u))) {
        return dead;
    }
    let origin = vec2<i32>(vec2<u32>(g & 1u, g >> 1u) * TILE);
    let texel = origin + vec2<i32>(cell);
    let front = textureLoad(front_normal, texel, 0);
    if (front.w < 1.0) {
        return dead;
    }
    let l = params.to_light.xyz;
    let uv = (vec2<f32>(cell) + vec2<f32>(0.5)) / TILE_F;
    let a = vec3<f32>(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, textureLoad(front_depth, texel, 0));
    let entry = (params.group_inv[g] * vec4<f32>(a, 1.0)).xyz;
    // Glass in the shadow of an opaque caster receives no sun to bend.
    let to_uv = vec3<f32>(0.5, -0.5, 1.0);
    let shift = vec3<f32>(0.5, 0.5, 0.0);
    let lit = (params.cascade_vp * vec4<f32>(entry, 1.0)).xyz * to_uv + shift;
    if (lit.z - opaque_at(lit.xy) > 1.5 * params.cascade.x * params.cascade.y) {
        return dead;
    }

    let ior = front.w;
    let root = (ior - 1.0) / (ior + 1.0);
    let f0 = root * root;
    var n1 = normalize(front.xyz);
    n1 = select(-n1, n1, dot(n1, l) >= 0.0);
    let inside = refract(-l, n1, 1.0 / ior);
    // Where the bent ray leaves: the point of the ray at the back face's depth, found by
    // fixed-point iteration on the back depth buffer.
    let b = (params.group_vp[g] * vec4<f32>(inside, 0.0)).xyz;
    var t = 0.0;
    var found = false;
    var exit_normal = vec3<f32>(0.0);
    if (b.z > 1e-9) {
        for (var i = 0; i < 6; i++) {
            let back = back_at(origin, a.xy + b.xy * t);
            if (back.weight > 0.0) {
                t = max((back.depth - a.z) / b.z, 0.0);
                exit_normal = back.normal;
                found = true;
            }
        }
    }
    // Glass without a back face (an open sheet) passes the light straight.
    var out = -l;
    var pass_through = 1.0;
    var leave = entry;
    if (found && dot(exit_normal, exit_normal) > 1e-12) {
        var n2 = normalize(exit_normal);
        n2 = select(-n2, n2, dot(n2, inside) >= 0.0);
        out = refract(inside, -n2, ior);
        if (dot(out, out) < 0.5) {
            // Total internal reflection: the ray does not leave here.
            return dead;
        }
        leave = (params.group_inv[g] * vec4<f32>(a + b * t, 1.0)).xyz;
        // The transmittance product already holds the Fresnel loss at normal incidence, so a flat
        // slab passes exactly its straight tint.
        let straight = (1.0 - f0) * (1.0 - f0);
        pass_through = schlick_pass(f0, dot(n1, l)) * schlick_pass(f0, dot(out, n2)) / straight;
    }

    let start = (params.cascade_vp * vec4<f32>(leave, 1.0)).xyz * to_uv + shift;
    let v = (params.cascade_vp * vec4<f32>(out, 0.0)).xyz * to_uv;
    if (v.z <= 0.02 * params.cascade.y) {
        return dead;
    }
    var land = march(start, v, info.x);
    if (land.w < 0.5) {
        // A receiver that casts no shadow is not in the map: with nothing opaque below the glass
        // the light keeps its straight path, as the plain transmittance would give.
        if (opaque_at(start.xy) < 1.0) {
            return dead;
        }
        land = vec4<f32>(start.xy, 1.0, 1.0);
    }
    let area = f32(stride) * info.y / params.cascade.w;
    let tint = textureLoad(transmittance, texel, 0).rgb;
    return Photon(
        vec4<f32>(land.xy * params.to_light.w, land.z, 1.0),
        vec4<f32>(tint * pass_through * area * area, 0.0),
    );
}

@compute @workgroup_size(8, 8, 1)
fn cs_photons(@builtin(global_invocation_id) id: vec3<u32>) {
    if (id.z >= GROUPS || any(id.xy >= vec2<u32>(TILE))) {
        return;
    }
    photons_out[(id.z * TILE + id.y) * TILE + id.x] = trace(id.z, id.xy);
}

// ---- Splat ----

struct SplatOutput {
    @builtin(position) clip_position: vec4<f32>,
    @location(0) @interpolate(flat) land: vec3<f32>,
    @location(1) @interpolate(flat) flux: vec3<f32>,
    @location(2) @interpolate(flat) sigma: f32,
}

// Landing distance to the nearer of the two neighbouring rays on one axis (texels), `stride` cells
// or `step` photons away; `fallback` when neither landed.
fn neighbour_gap(index: u32, at: u32, stride: u32, step: u32, land: vec2<f32>, fallback: f32) -> f32 {
    var gap = 1e9;
    if (at >= stride) {
        let p = photons_in[index - step].land;
        gap = select(gap, distance(p.xy, land), p.w > 0.5);
    }
    if (at + stride < TILE) {
        let p = photons_in[index + step].land;
        gap = select(gap, min(gap, distance(p.xy, land)), p.w > 0.5);
    }
    return select(gap, fallback, gap > 1e8);
}

// Half width of a splat, in standard deviations.
const SPLAT_CUT: f32 = 2.5;
// Share of a 2D Gaussian inside the square of that half width.
const SPLAT_KEPT: f32 = 0.9753;

@vertex
fn vs_splat(@builtin(vertex_index) corner: u32, @builtin(instance_index) index: u32) -> SplatOutput {
    let photon = photons_in[index];
    if (photon.land.w < 0.5) {
        // Four equal corners: nothing is rasterized.
        return SplatOutput(vec4<f32>(0.0, 0.0, 0.0, 1.0), vec3<f32>(0.0), vec3<f32>(0.0), 1.0);
    }
    let cell = index % (TILE * TILE);
    let group = min(index / (TILE * TILE), GROUPS - 1u);
    let stride = ray_stride(group);
    let spread = f32(stride) * params.group_info[group].y / params.cascade.w;
    let gap = max(
        neighbour_gap(index, cell % TILE, stride, stride, photon.land.xy, spread),
        neighbour_gap(index, cell / TILE, stride, stride * TILE, photon.land.xy, spread),
    );
    // Wide enough to close the gaps between neighbouring rays, never under a texel's filter.
    let sigma = clamp(0.6 * gap, 0.7, 5.0);
    let side = vec2<f32>(f32(corner & 1u), f32(corner >> 1u)) * 2.0 - vec2<f32>(1.0);
    let at = (photon.land.xy + side * sigma * SPLAT_CUT) / params.to_light.w;
    return SplatOutput(
        vec4<f32>(at.x * 2.0 - 1.0, 1.0 - at.y * 2.0, 0.0, 1.0),
        photon.land.xyz,
        photon.flux.rgb,
        sigma,
    );
}

@fragment
fn fs_splat(in: SplatOutput) -> @location(0) vec4<f32> {
    let offset = in.clip_position.xy - in.land.xy;
    let d2 = dot(offset, offset);
    // Only the surface the ray landed on takes the splat, not one above or below it in the map.
    let surface = opaque_at(in.clip_position.xy / params.to_light.w);
    let slack = params.cascade.y * (2.0 * sqrt(d2) * params.cascade.w + 3.0 * params.cascade.x);
    if (abs(surface - in.land.z) > slack) {
        discard;
    }
    let s2 = in.sigma * in.sigma;
    let weight = exp(-0.5 * d2 / s2) / (SPLAT_KEPT * 6.2831853 * s2);
    return vec4<f32>(in.flux * weight, 0.0);
}

// ---- Encode ----

@vertex
fn vs_full(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
    let p = vec2<f32>(f32((index << 1u) & 2u), f32(index & 2u));
    return vec4<f32>(p * 2.0 - vec2<f32>(1.0), 0.0, 1.0);
}

// Shared-exponent RGB in 8-bit channels (a = exponent + 128; 0 = no light): the layer lives in
// the transmittance array, and a focused spot is many times brighter than the sun.
@fragment
fn fs_encode(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let c = max(textureLoad(irradiance, vec2<i32>(position.xy), 0).rgb, vec3<f32>(0.0));
    let peak = max(c.r, max(c.g, c.b));
    if (peak < 1e-4) {
        return vec4<f32>(0.0);
    }
    let exponent = clamp(ceil(log2(min(peak, 60000.0))), -14.0, 16.0);
    return vec4<f32>(c * exp2(-exponent), (exponent + 128.0) / 255.0);
}
