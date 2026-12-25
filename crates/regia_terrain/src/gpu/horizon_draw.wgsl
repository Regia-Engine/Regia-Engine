// SPDX-License-Identifier: MPL-2.0
// Far-field horizon strip (ADR-16492). Fullscreen triangle after the sky.
// The vertex sits at depth 0.999 so the LessEqual test fails on nearer
// geometry and passes where the depth is still the far clear. Coverage 0
// and a seam weight of 0 discard, which leaves the sky.

struct HorizonUniform {
    center_radius: vec4<f32>,
    elev: vec4<f32>,
    ground: vec4<f32>,
    grid: vec4<f32>,
    counts: vec4<u32>,
    counts2: vec4<u32>,
    sun_dir: vec4<f32>,
    sun_color: vec4<f32>,
    sky: vec4<f32>,
    ground_ambient: vec4<f32>,
    fog_color: vec4<f32>,
    fog_params: vec4<f32>,
    fog_linear: vec4<f32>,
    eye: vec4<f32>,
    extent: vec4<f32>,
    inv: mat4x4<f32>,
}

@group(0) @binding(0) var<uniform> u: HorizonUniform;
@group(0) @binding(1) var<storage, read> albedo_cov: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read> normal_depth: array<vec4<f32>>;
@group(0) @binding(3) var<storage, read> heights: array<f32>;

struct HorizonVs {
    @builtin(position) clip: vec4<f32>,
    @location(0) ndc: vec2<f32>,
}

@vertex
fn vs_horizon(@builtin(vertex_index) index: u32) -> HorizonVs {
    let x = select(-1.0, 3.0, index == 1u);
    let y = select(-1.0, 3.0, index == 2u);
    return HorizonVs(vec4<f32>(x, y, 0.999, 1.0), vec2<f32>(x, y));
}

fn seam_weight(depth: f32) -> f32 {
    let band = max(u.extent.w, 1.0e-3);
    let t = clamp((depth - (u.center_radius.w - band * 0.5)) / band, 0.0, 1.0);
    return t * t * (3.0 - 2.0 * t);
}

fn fog_amount(distance: f32, world_y: f32) -> f32 {
    if u.fog_params.w < 0.5 || distance <= 0.0 {
        return 0.0;
    }
    if u.fog_linear.x > 0.5 {
        let span = max(u.fog_linear.z - u.fog_linear.y, 1.0e-3);
        return clamp((distance - u.fog_linear.y) / span, 0.0, 1.0);
    }
    if u.fog_params.x <= 0.0 {
        return 0.0;
    }
    let height_density = u.fog_params.x * exp(-u.fog_params.y * (world_y - u.fog_params.z));
    return 1.0 - exp(-max(distance, 0.0) * max(height_density, 0.0));
}

fn wrap_col(column: i32, columns: i32) -> i32 {
    let m = column % columns;
    if m < 0 {
        return m + columns;
    }
    return m;
}

fn load_texel(column: i32, row: i32) -> vec4<f32> {
    let columns = i32(u.counts.x);
    let rows = i32(u.counts.y);
    if rows <= 0 || columns <= 0 {
        return vec4<f32>(0.0);
    }
    let row_c = clamp(row, 0, rows - 1);
    let col_c = wrap_col(column, columns);
    let index = u32(row_c) * u.counts.x + u32(col_c);
    let albedo = albedo_cov[index];
    let normal = normal_depth[index];
    let height = heights[index];
    let coverage = albedo.w;
    if coverage <= 0.0 {
        return vec4<f32>(0.0);
    }
    let toward = normalize(-u.sun_dir.xyz);
    let n = normalize(normal.xyz);
    let ndotl = max(dot(n, toward), 0.0);
    let hemi = clamp(n.y, -1.0, 1.0) * 0.5 + 0.5;
    let ambient = mix(u.ground_ambient.xyz, u.sky.xyz, vec3<f32>(hemi));
    let lit = albedo.xyz * (u.sun_color.xyz * ndotl + ambient);
    let fog = fog_amount(normal.w, height);
    let rgb = mix(lit, u.fog_color.xyz, vec3<f32>(fog));
    let alpha = seam_weight(normal.w) * clamp(coverage, 0.0, 1.0);
    return vec4<f32>(rgb, alpha);
}

@fragment
fn fs_horizon(in: HorizonVs) -> @location(0) vec4<f32> {
    let clip = vec4<f32>(in.ndc, 1.0, 1.0);
    let world_h = u.inv * clip;
    let world = world_h.xyz / max(world_h.w, 1.0e-8);
    let dir = normalize(world - u.eye.xyz);
    let yaw = atan2(dir.x, dir.z);
    let yaw01 = fract(yaw / 6.283185307179586);
    let elev = atan2(dir.y, length(dir.xz));
    let span = max(u.elev.y, 1.0e-4);
    let v = (elev - u.elev.x) / span;
    if v < 0.0 || v >= 1.0 {
        discard;
    }
    let cols = f32(max(u.counts.x, 1u));
    let rows = f32(max(u.counts.y, 1u));
    let fu = yaw01 * cols - 0.5;
    let fv = v * rows - 0.5;
    let c0 = i32(floor(fu));
    let r0 = i32(floor(fv));
    let tx = fract(fu);
    let ty = fract(fv);
    let a = load_texel(c0, r0);
    let b = load_texel(c0 + 1, r0);
    let c = load_texel(c0, r0 + 1);
    let d = load_texel(c0 + 1, r0 + 1);
    let row0 = mix(a, b, tx);
    let row1 = mix(c, d, tx);
    let shaded = mix(row0, row1, ty);
    if shaded.a <= 0.0 {
        discard;
    }
    return shaded;
}
