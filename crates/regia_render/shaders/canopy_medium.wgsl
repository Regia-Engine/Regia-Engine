// SPDX-License-Identifier: MPL-2.0

// Compute passes for the far-field canopy density clipmap (ADR-16450):
// - `cs_fill_clear`: zeroes the atomic accumulation scratch buffer for one dirty box.
// - `cs_fill_splat`: splats world-space proxy canopy voxels into the dirty box by exact
//   box-overlap volume fraction, conserving leaf area (LAI) across voxel resolutions.
// - `cs_fill_resolve`: converts accumulated leaf area and weighted albedo to density
//   (`sqrt(rho / RHO_MAX)`) and stores into the toroidal `Rgba8Unorm` 3D density texture.
// - `cs_derive`: integrates Beer-Lambert sun transmittance (`G = 0.5`) and six cosine-weighted
//   upward sky-visibility cones via exact 3D DDA (Amanatides & Woo 1987), packing `Rg8Unorm`
//   rows at 256-byte alignment into the scratch buffer for `copy_buffer_to_texture`.
// - `cs_column`: computes per-column density-weighted mean leaf albedo and canopy-top sun
//   transmittance `T_top`, storing into the `Rgba8Unorm` 2D-array column map.

const CLIPMAP_XZ: i32 = 128;
const CLIPMAP_Y: i32 = 32;
// Fixed-point leaf-area scale (1024 units = 1 m^2).
const AREA_SCALE: f32 = 1024.0;
// Maximum encoded leaf area density (m^2 / m^3), stored as sqrt(rho / RHO_MAX) in density.a.
const RHO_MAX: f32 = 4.0;
// Spherical leaf-angle projection factor (Ross 1981).
const LEAF_G: f32 = 0.5;
// Row stride in u32 words for copy_buffer_to_texture (256 bytes = 64 u32s).
const ROW_U32S: u32 = 64u;
// Maximum DDA steps per ray.
const MAX_SUN_STEPS: i32 = 64;
const MAX_CONE_STEPS: i32 = 40;
// Optical depth early-out (exp(-6.5) < 0.0015 < 0.5 / 255).
const MAX_OPTICAL_DEPTH: f32 = 6.5;

struct CanopyDispatchParams {
    // xyz = world-grid minimum corner of the active clipmap level (integer voxel coords),
    // w = slice_base (0 or 32) in the stacked 3D textures.
    origin_slice: vec4<i32>,
    // xyz = world-grid minimum corner of the dirty box being processed,
    // w = layer index (0 or 1) in the 2D-array column texture.
    box_min_layer: vec4<i32>,
    // xyz = dirty box dimensions (bw, bh, bd),
    // w = mode flag for `cs_derive` (1 = paired X, 0 = single X).
    box_dims_count: vec4<u32>,
    // xyz = unit vector toward the sun, w = cell_m (4.0 or 16.0).
    sun_cell: vec4<f32>,
    // x = base index in `splats`, y = splat count for `cs_fill_splat`,
    // z = upper local-Y slice bound `max_canopy_ly` (0..=32), w = lower `min_canopy_ly` (0..=32).
    splat_range: vec4<u32>,
}

struct CanopySplatVoxel {
    // xyz = world center (m), w = half-extent (m).
    pos_half: vec4<f32>,
    // rgb = linear leaf albedo, a = total leaf area (m^2).
    albedo_area: vec4<f32>,
}

// Group 0: per-dispatch parameters (shared by all entry points).
@group(0) @binding(0) var<uniform> params: CanopyDispatchParams;

// Group 1: fill passes (`cs_fill_clear`, `cs_fill_splat`, `cs_fill_resolve`).
@group(1) @binding(0) var<storage, read> splats: array<CanopySplatVoxel>;
@group(1) @binding(1) var<storage, read_write> accum: array<atomic<u32>>;
@group(1) @binding(2) var density_out: texture_storage_3d<rgba8unorm, write>;

// Group 2: derive pass (`cs_derive`).
@group(2) @binding(0) var density_in: texture_3d<f32>;
@group(2) @binding(1) var<storage, read_write> packed_out: array<u32>;

// Group 3: column pass (`cs_column`).
@group(3) @binding(0) var density_col_in: texture_3d<f32>;
@group(3) @binding(1) var derived_in: texture_3d<f32>;
@group(3) @binding(2) var column_out: texture_storage_2d_array<rgba8unorm, write>;

fn wrap_xz(g: i32) -> i32 {
    return ((g % CLIPMAP_XZ) + CLIPMAP_XZ) % CLIPMAP_XZ;
}

// Maps a toroidal texture coordinate `t` in [0, 128) to the unique active world-grid
// coordinate inside [origin_g, origin_g + 128).
fn texel_to_world_xz(t: i32, origin_g: i32) -> i32 {
    let origin_t = wrap_xz(origin_g);
    let delta = ((t - origin_t) % CLIPMAP_XZ + CLIPMAP_XZ) % CLIPMAP_XZ;
    return origin_g + delta;
}

@compute @workgroup_size(64, 1, 1)
fn cs_fill_clear(@builtin(global_invocation_id) gid: vec3<u32>) {
    let max_ly = min(params.splat_range.z, u32(CLIPMAP_Y));
    let lo_ly = min(params.splat_range.w, max_ly);
    let active_h = max_ly - lo_ly;
    let total = params.box_dims_count.x * active_h * params.box_dims_count.z * 4u;
    if (gid.x >= total) {
        return;
    }
    atomicStore(&accum[gid.x], 0u);
}

@compute @workgroup_size(64, 1, 1)
fn cs_fill_splat(@builtin(global_invocation_id) gid: vec3<u32>) {
    let idx = gid.x;
    if (idx >= params.splat_range.y) {
        return;
    }
    let max_ly = min(i32(params.splat_range.z), CLIPMAP_Y);
    let lo_ly = min(i32(params.splat_range.w), max_ly);
    let active_h = max_ly - lo_ly;
    if (active_h <= 0) {
        return;
    }
    let sv = splats[params.splat_range.x + idx];
    let half = sv.pos_half.w;
    let area = sv.albedo_area.w;
    if (half <= 0.0 || area <= 0.0) {
        return;
    }
    let cell = params.sun_cell.w;
    let inv_cell = 1.0 / max(cell, 1e-6);
    // On coarse 16 m level 1, widen horizontal splat support by +0.75*cell (leaf-area-
    // conserving horizontal prefilter in XZ) so diagonal clearing borders stay smooth under
    // single-tap hardware trilinear sampling without extra fragment taps or cross-slab writes.
    let pad_xz = select(0.0, 0.75 * cell, cell >= 12.0);
    let half_xz = half + pad_xz;
    let p_min = sv.pos_half.xyz - vec3<f32>(half_xz, half, half_xz);
    let p_max = sv.pos_half.xyz + vec3<f32>(half_xz, half, half_xz);
    let b_min = params.box_min_layer.xyz;
    let b_dims = vec3<i32>(params.box_dims_count.xyz);
    let b_max = b_min + b_dims;
    let y_min_g = max(b_min.y, params.origin_slice.y + lo_ly);
    let y_max_g = min(b_max.y, params.origin_slice.y + max_ly);
    let g_min = vec3<i32>(
        max(i32(floor(p_min.x * inv_cell)), b_min.x),
        max(i32(floor(p_min.y * inv_cell)), y_min_g),
        max(i32(floor(p_min.z * inv_cell)), b_min.z),
    );
    let g_max = vec3<i32>(
        min(i32(floor((p_max.x - 1e-5) * inv_cell)), b_max.x - 1),
        min(i32(floor((p_max.y - 1e-5) * inv_cell)), y_max_g - 1),
        min(i32(floor((p_max.z - 1e-5) * inv_cell)), b_max.z - 1),
    );
    if (g_min.x > g_max.x || g_min.y > g_max.y || g_min.z > g_max.z) {
        return;
    }
    let s_vol = max((2.0 * half_xz) * (2.0 * half) * (2.0 * half_xz), 1e-9);
    let bw = i32(params.box_dims_count.x);
    let rgb = clamp(sv.albedo_area.rgb, vec3<f32>(0.0), vec3<f32>(1.0));
    for (var gz = g_min.z; gz <= g_max.z; gz = gz + 1) {
        let z0 = max(p_min.z, f32(gz) * cell);
        let z1 = min(p_max.z, f32(gz + 1) * cell);
        let oz = max(z1 - z0, 0.0);
        if (oz <= 0.0) {
            continue;
        }
        let lz = gz - b_min.z;
        for (var gy = g_min.y; gy <= g_max.y; gy = gy + 1) {
            let y0 = max(p_min.y, f32(gy) * cell);
            let y1 = min(p_max.y, f32(gy + 1) * cell);
            let oy = max(y1 - y0, 0.0);
            if (oy <= 0.0) {
                continue;
            }
            let ay = (gy - params.origin_slice.y) - lo_ly;
            for (var gx = g_min.x; gx <= g_max.x; gx = gx + 1) {
                let x0 = max(p_min.x, f32(gx) * cell);
                let x1 = min(p_max.x, f32(gx + 1) * cell);
                let ox = max(x1 - x0, 0.0);
                if (ox <= 0.0) {
                    continue;
                }
                let frac = (ox * oy * oz) / s_vol;
                let contrib = area * frac;
                let q_area = u32(round(contrib * AREA_SCALE));
                if (q_area == 0u) {
                    continue;
                }
                let q_r = u32(round(contrib * rgb.r * AREA_SCALE));
                let q_g = u32(round(contrib * rgb.g * AREA_SCALE));
                let q_b = u32(round(contrib * rgb.b * AREA_SCALE));
                let lx = gx - b_min.x;
                let base = u32(((lz * active_h + ay) * bw + lx) * 4);
                atomicAdd(&accum[base + 0u], q_r);
                atomicAdd(&accum[base + 1u], q_g);
                atomicAdd(&accum[base + 2u], q_b);
                atomicAdd(&accum[base + 3u], q_area);
            }
        }
    }
}

@compute @workgroup_size(4, 4, 4)
fn cs_fill_resolve(@builtin(global_invocation_id) gid: vec3<u32>) {
    let dims = params.box_dims_count.xyz;
    if (gid.x >= dims.x || gid.y >= dims.y || gid.z >= dims.z) {
        return;
    }
    let g = params.box_min_layer.xyz + vec3<i32>(gid);
    let ly = g.y - params.origin_slice.y;
    let max_ly = min(i32(params.splat_range.z), CLIPMAP_Y);
    let lo_ly = min(i32(params.splat_range.w), max_ly);
    var albedo = vec3<f32>(0.0);
    var enc_rho = 0.0;
    if (params.splat_range.y > 0u && ly >= lo_ly && ly < max_ly) {
        let active_h = u32(max_ly - lo_ly);
        let ay = u32(ly - lo_ly);
        let idx = ((gid.z * active_h + ay) * dims.x + gid.x) * 4u;
        let q_r = atomicLoad(&accum[idx + 0u]);
        let q_g = atomicLoad(&accum[idx + 1u]);
        let q_b = atomicLoad(&accum[idx + 2u]);
        let q_area = atomicLoad(&accum[idx + 3u]);
        if (q_area > 0u) {
            let cell = params.sun_cell.w;
            let area = f32(q_area) / AREA_SCALE;
            let rho = area / max(cell * cell * cell, 1e-6);
            enc_rho = sqrt(clamp(rho / RHO_MAX, 0.0, 1.0));
            albedo = clamp(vec3<f32>(f32(q_r), f32(q_g), f32(q_b)) / f32(q_area), vec3<f32>(0.0), vec3<f32>(1.0));
        }
    }
    let tx = wrap_xz(g.x);
    let ty = params.origin_slice.w + ly;
    let tz = wrap_xz(g.z);
    if (ty >= params.origin_slice.w && ty < params.origin_slice.w + CLIPMAP_Y) {
        textureStore(density_out, vec3<i32>(tx, ty, tz), vec4<f32>(albedo, enc_rho));
    }
}

fn load_rho(g: vec3<i32>, origin_g: vec3<i32>, slice_base: i32) -> f32 {
    let tx = wrap_xz(g.x);
    let ty = slice_base + (g.y - origin_g.y);
    let tz = wrap_xz(g.z);
    let enc = textureLoad(density_in, vec3<i32>(tx, ty, tz), 0).a;
    return enc * enc * RHO_MAX;
}

// Exact 3D DDA integration of `G * integral(rho ds)` from the center of voxel `start_g`
// along unit direction `dir` (with dir.y > 0) until exiting the active clipmap bounds or
// reaching `max_steps` or `MAX_OPTICAL_DEPTH` (Amanatides & Woo 1987).
fn trace_optical_depth(
    start_g: vec3<i32>,
    dir: vec3<f32>,
    origin_g: vec3<i32>,
    slice_base: i32,
    cell_m: f32,
    max_steps: i32,
    lo_gy: i32,
    hi_gy: i32,
) -> f32 {
    var g = start_g;
    let hi_xz = origin_g.xz + vec2<i32>(CLIPMAP_XZ - 1, CLIPMAP_XZ - 1);
    let step_x = select(-1, 1, dir.x >= 0.0);
    let step_y = select(-1, 1, dir.y >= 0.0);
    let step_z = select(-1, 1, dir.z >= 0.0);
    let inv_x = select(1e30, abs(1.0 / dir.x), abs(dir.x) > 1e-6);
    let inv_y = select(1e30, abs(1.0 / dir.y), abs(dir.y) > 1e-6);
    let inv_z = select(1e30, abs(1.0 / dir.z), abs(dir.z) > 1e-6);
    var t_max_x = 0.5 * inv_x;
    var t_max_y = 0.5 * inv_y;
    var t_max_z = 0.5 * inv_z;
    var t = 0.0;
    // Analytically jump through empty air/ground below `lo_gy` so rays starting under the
    // canopy enter `lo_gy` in O(1) without spending DDA iterations on empty slices.
    if (g.y < lo_gy && dir.y > 1e-6) {
        let t_enter = (f32(lo_gy - start_g.y) - 0.5) * inv_y;
        let px = f32(start_g.x) + 0.5 + dir.x * t_enter;
        let pz = f32(start_g.z) + 0.5 + dir.z * t_enter;
        let gx = i32(floor(px));
        let gz = i32(floor(pz));
        g = vec3<i32>(gx, lo_gy, gz);
        t = t_enter;
        let next_x = select(f32(gx), f32(gx + 1), dir.x >= 0.0);
        let next_z = select(f32(gz), f32(gz + 1), dir.z >= 0.0);
        t_max_x = select(1e30, t_enter + abs(next_x - px) * inv_x, abs(dir.x) > 1e-6);
        t_max_y = t_enter + inv_y;
        t_max_z = select(1e30, t_enter + abs(next_z - pz) * inv_z, abs(dir.z) > 1e-6);
    }
    var optical = 0.0;
    for (var s = 0; s < max_steps; s = s + 1) {
        if (g.y < origin_g.y || g.y >= hi_gy) {
            break;
        }
        let next_t = min(t_max_x, min(t_max_y, t_max_z));
        if (g.y >= lo_gy) {
            let dt_m = (next_t - t) * cell_m;
            let sample_g = vec3<i32>(
                clamp(g.x, origin_g.x, hi_xz.x),
                g.y,
                clamp(g.z, origin_g.z, hi_xz.y),
            );
            let rho = load_rho(sample_g, origin_g, slice_base);
            if (rho > 0.0) {
                optical += LEAF_G * rho * dt_m;
                if (optical >= MAX_OPTICAL_DEPTH) {
                    return MAX_OPTICAL_DEPTH;
                }
            }
        }
        t = next_t;
        if (t_max_x <= t_max_y && t_max_x <= t_max_z) {
            g.x += step_x;
            t_max_x += inv_x;
        } else if (t_max_y <= t_max_z) {
            g.y += step_y;
            t_max_y += inv_y;
        } else {
            g.z += step_z;
            t_max_z += inv_z;
        }
    }
    return optical;
}

// Six cosine-weighted upper-hemisphere directions (zenith + 5 azimuths at cos theta = sqrt(5/12),
// sin theta = sqrt(7/12)), each carrying equal weight 1/6.
fn sky_cone_dir(k: u32) -> vec3<f32> {
    // cos(theta) = sqrt(5/12) = 0.64549722, sin(theta) = sqrt(7/12) = 0.76376262
    let sy = 0.64549722;
    let sr = 0.76376262;
    if (k == 0u) {
        return vec3<f32>(0.0, 1.0, 0.0);
    }
    let ang = f32(k - 1u) * 1.25663706;
    return vec3<f32>(sr * cos(ang), sy, sr * sin(ang));
}

fn derive_voxel(
    g: vec3<i32>,
    origin_g: vec3<i32>,
    slice_base: i32,
    cell_m: f32,
    sun_dir: vec3<f32>,
    lo_gy: i32,
    hi_gy: i32,
) -> u32 {
    if (g.y >= hi_gy || lo_gy >= hi_gy) {
        return 255u | (255u << 8u);
    }
    var sun_t = 0.0;
    if (sun_dir.y > 0.005) {
        let clamped_sun = normalize(vec3<f32>(sun_dir.x, max(sun_dir.y, 0.02), sun_dir.z));
        let sun_opt = trace_optical_depth(g, clamped_sun, origin_g, slice_base, cell_m, MAX_SUN_STEPS, lo_gy, hi_gy);
        sun_t = exp(-sun_opt);
    }
    var sky_sum = 0.0;
    for (var k = 0u; k < 6u; k = k + 1u) {
        let d = sky_cone_dir(k);
        let opt = trace_optical_depth(g, d, origin_g, slice_base, cell_m, MAX_CONE_STEPS, lo_gy, hi_gy);
        sky_sum += exp(-opt);
    }
    let sky_v = sky_sum * (1.0 / 6.0);
    let r8 = u32(clamp(round(sun_t * 255.0), 0.0, 255.0));
    let g8 = u32(clamp(round(sky_v * 255.0), 0.0, 255.0));
    return r8 | (g8 << 8u);
}

var<workgroup> wg_tv: array<u32, 64>;

@compute @workgroup_size(8, 1, 8)
fn cs_derive(
    @builtin(global_invocation_id) gid: vec3<u32>,
    @builtin(local_invocation_id) lid: vec3<u32>,
) {
    let dims = params.box_dims_count.xyz;
    let paired = params.box_dims_count.w != 0u;
    let in_bounds = gid.x < dims.x && gid.y < dims.y && gid.z < dims.z;
    let origin_g = params.origin_slice.xyz;
    let slice_base = params.origin_slice.w;
    let cell_m = params.sun_cell.w;
    let sun_dir = params.sun_cell.xyz;
    let max_ly = min(i32(params.splat_range.z), CLIPMAP_Y);
    let lo_ly = min(i32(params.splat_range.w), max_ly);
    let lo_gy = origin_g.y + lo_ly;
    let hi_gy = origin_g.y + max_ly;
    // `box_min_layer` carries texture-space (tx_start, 0, tz_start, layer) for derive and
    // column passes so `packed_out` maps linearly to `copy_buffer_to_texture` with no wrap split.
    let tx_start = params.box_min_layer.x;
    let tz_start = params.box_min_layer.z;
    let gy = origin_g.y + i32(gid.y);
    var tv16 = 0u;
    if (in_bounds) {
        let gx = texel_to_world_xz(tx_start + i32(gid.x), origin_g.x);
        let gz = texel_to_world_xz(tz_start + i32(gid.z), origin_g.z);
        tv16 = derive_voxel(vec3<i32>(gx, gy, gz), origin_g, slice_base, cell_m, sun_dir, lo_gy, hi_gy);
    }
    let lidx = lid.z * 8u + lid.x;
    wg_tv[lidx] = tv16;
    workgroupBarrier();
    if (!in_bounds) {
        return;
    }
    if (paired) {
        if ((lid.x & 1u) == 0u) {
            let hi16 = select(0u, wg_tv[lidx + 1u], gid.x + 1u < dims.x);
            let out_idx = (gid.z * dims.y + gid.y) * ROW_U32S + (gid.x >> 1u);
            packed_out[out_idx] = tv16 | (hi16 << 16u);
        }
    } else {
        let out_idx = (gid.z * dims.y + gid.y) * ROW_U32S + (gid.x >> 1u);
        packed_out[out_idx] = tv16;
    }
}

fn column_neighbor_offset(ni: i32) -> vec2<i32> {
    if (ni == 0) {
        return vec2<i32>(1, 0);
    }
    if (ni == 1) {
        return vec2<i32>(-1, 0);
    }
    if (ni == 2) {
        return vec2<i32>(0, 1);
    }
    return vec2<i32>(0, -1);
}

@compute @workgroup_size(8, 8, 1)
fn cs_column(@builtin(global_invocation_id) gid: vec3<u32>) {
    let dims = params.box_dims_count.xyz;
    if (gid.x >= dims.x || gid.y >= dims.z) {
        return;
    }
    let tx = params.box_min_layer.x + i32(gid.x);
    let tz = params.box_min_layer.z + i32(gid.y);
    let slice_base = params.origin_slice.w;
    let layer = params.box_min_layer.w;

    let max_ly = min(i32(params.splat_range.z), CLIPMAP_Y);
    let lo_ly = min(i32(params.splat_range.w), max_ly);
    var mean_albedo = vec3<f32>(0.12, 0.22, 0.06);
    var top_t = 1.0;
    if (max_ly <= lo_ly) {
        textureStore(column_out, vec2<i32>(tx, tz), layer, vec4<f32>(mean_albedo, top_t));
        return;
    }
    var sum_albedo = vec3<f32>(0.0);
    var sum_rho = 0.0;
    var top_ly = -1;
    for (var ly = lo_ly; ly < max_ly; ly = ly + 1) {
        let d = textureLoad(density_col_in, vec3<i32>(tx, slice_base + ly, tz), 0);
        let rho = d.a * d.a * RHO_MAX;
        if (rho > 1e-4) {
            sum_albedo += d.rgb * rho;
            sum_rho += rho;
            top_ly = ly;
        }
    }
    if (sum_rho > 1e-5) {
        mean_albedo = clamp(sum_albedo / sum_rho, vec3<f32>(0.0), vec3<f32>(1.0));
        let top_sample_y = min(top_ly + 1, CLIPMAP_Y - 1);
        top_t = textureLoad(derived_in, vec3<i32>(tx, slice_base + top_sample_y, tz), 0).r;
    } else if (max_ly > lo_ly) {
        // Clearing edge fallback: check immediate XZ neighbors so points under an adjacent
        // canopy edge still get that canopy's leaf tint instead of a hardcoded default.
        var n_albedo = vec3<f32>(0.0);
        var n_rho = 0.0;
        for (var ni = 0; ni < 4; ni = ni + 1) {
            let off = column_neighbor_offset(ni);
            let ntx = wrap_xz(tx + off.x);
            let ntz = wrap_xz(tz + off.y);
            for (var ly = lo_ly; ly < max_ly; ly = ly + 1) {
                let d = textureLoad(density_col_in, vec3<i32>(ntx, slice_base + ly, ntz), 0);
                let rho = d.a * d.a * RHO_MAX;
                if (rho > 1e-4) {
                    n_albedo += d.rgb * rho;
                    n_rho += rho;
                }
            }
        }
        if (n_rho > 1e-5) {
            mean_albedo = clamp(n_albedo / n_rho, vec3<f32>(0.0), vec3<f32>(1.0));
        }
    }
    textureStore(column_out, vec2<i32>(tx, tz), layer, vec4<f32>(mean_albedo, top_t));
}
