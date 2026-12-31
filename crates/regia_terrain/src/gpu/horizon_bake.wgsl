// SPDX-License-Identifier: MPL-2.0
// Budgeted horizon bake (ADR-16492). One thread traces one strip texel.
// The host dispatches only the texels this frame's ray budget allows.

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
@group(0) @binding(1) var<storage, read> grid_h: array<f32>;
@group(0) @binding(2) var<storage, read> proxies: array<vec4<f32>>;
@group(0) @binding(3) var<storage, read> cards: array<vec4<f32>>;
@group(0) @binding(4) var<storage, read_write> albedo_cov: array<vec4<f32>>;
@group(0) @binding(5) var<storage, read_write> normal_depth: array<vec4<f32>>;
@group(0) @binding(6) var<storage, read_write> heights: array<f32>;

fn ray_dir(index: u32) -> vec3<f32> {
    let columns = max(u.counts.x, 1u);
    let rows = max(u.counts.y, 1u);
    let column = index % columns;
    let row = index / columns;
    let yaw = (f32(column) + 0.5) / f32(columns) * 6.283185307179586;
    let elev = u.elev.x + (f32(row) + 0.5) / f32(rows) * u.elev.y;
    let ce = cos(elev);
    return normalize(vec3<f32>(sin(yaw) * ce, sin(elev), cos(yaw) * ce));
}

fn sample_grid(u_coord: f32, v_coord: f32) -> f32 {
    let width = max(u.counts2.z, 2u);
    let depth = max(u.counts2.w, 2u);
    let x0 = min(u32(max(floor(u_coord), 0.0)), width - 2u);
    let z0 = min(u32(max(floor(v_coord), 0.0)), depth - 2u);
    let tx = clamp(u_coord - f32(x0), 0.0, 1.0);
    let tz = clamp(v_coord - f32(z0), 0.0, 1.0);
    let h00 = grid_h[z0 * width + x0];
    let h10 = grid_h[z0 * width + x0 + 1u];
    let h01 = grid_h[(z0 + 1u) * width + x0];
    let h11 = grid_h[(z0 + 1u) * width + x0 + 1u];
    let hx0 = h00 + (h10 - h00) * tx;
    let hx1 = h01 + (h11 - h01) * tx;
    return hx0 + (hx1 - hx0) * tz;
}

@compute @workgroup_size(64)
fn cs_bake(@builtin(global_invocation_id) gid: vec3<u32>) {
    if gid.x >= u.counts.w {
        return;
    }
    let index = u.counts.z + gid.x;
    let columns = max(u.counts.x, 1u);
    let rows = max(u.counts.y, 1u);
    if index >= columns * rows {
        return;
    }
    let origin = u.center_radius.xyz;
    let dir = ray_dir(index);
    var best_t = 1.0e20;
    var found = 0u;
    var albedo = vec3<f32>(0.0);
    var normal = vec3<f32>(0.0, 1.0, 0.0);
    var height = 0.0;

    if u.ground.w < 0.5 {
        if abs(dir.y) > 1.0e-6 {
            let t = (u.elev.w - origin.y) / dir.y;
            if t > 1.0e-3 && t < best_t {
                best_t = t;
                found = 1u;
                albedo = u.ground.xyz;
                normal = vec3<f32>(0.0, 1.0, 0.0);
                height = u.elev.w;
            }
        }
    } else {
        let steps = min(u.counts2.z + u.counts2.w, 64u);
        var t = 1.0e-3;
        var have_prev = 0u;
        var prev_gap = 0.0;
        for (var step = 0u; step < steps; step = step + 1u) {
            let point = origin + dir * t;
            let gu = (point.x - u.grid.x) / max(u.grid.z, 1.0e-4);
            let gv = (point.z - u.grid.y) / max(u.grid.z, 1.0e-4);
            let inside = gu >= 0.0 && gv >= 0.0 && gu <= f32(u.counts2.z - 1u) && gv <= f32(u.counts2.w - 1u);
            if inside {
                let h = sample_grid(gu, gv);
                let gap = point.y - h;
                if have_prev == 1u && prev_gap > 0.0 && gap <= 0.0 && t < best_t {
                    best_t = t;
                    found = 1u;
                    albedo = u.ground.xyz;
                    let spacing = max(u.grid.z, 1.0e-4);
                    let hl = sample_grid(max(gu - 1.0, 0.0), gv);
                    let hr = sample_grid(min(gu + 1.0, f32(u.counts2.z - 1u)), gv);
                    let hd = sample_grid(gu, max(gv - 1.0, 0.0));
                    let hu = sample_grid(gu, min(gv + 1.0, f32(u.counts2.w - 1u)));
                    normal = normalize(vec3<f32>(-(hr - hl), 2.0 * spacing, -(hu - hd)));
                    height = h;
                }
                prev_gap = gap;
                have_prev = 1u;
            } else {
                have_prev = 0u;
            }
            t = t + u.grid.z;
        }
    }

    let proxy_count = u.counts2.x;
    for (var p = 0u; p < proxy_count; p = p + 1u) {
        let body = proxies[p * 2u];
        let tint = proxies[p * 2u + 1u];
        let radius = body.w;
        if radius > 0.0 {
            let oc = origin - body.xyz;
            let b = dot(oc, dir);
            let c = dot(oc, oc) - radius * radius;
            let disc = b * b - c;
            if disc >= 0.0 {
                let root = sqrt(disc);
                let t0 = -b - root;
                let t1 = -b + root;
                var t = -1.0;
                if t0 > 1.0e-3 {
                    t = t0;
                } else if t1 > 1.0e-3 {
                    t = t1;
                }
                if t > 1.0e-3 && t < best_t {
                    let point = origin + dir * t;
                    best_t = t;
                    found = 1u;
                    albedo = tint.xyz;
                    normal = normalize(point - body.xyz);
                    height = point.y;
                }
            }
        }
    }

    let card_count = u.counts2.y;
    for (var c = 0u; c < card_count; c = c + 1u) {
        let body = cards[c * 2u];
        let extra = cards[c * 2u + 1u];
        let half_w = body.w;
        let half_h = extra.x;
        if half_w > 0.0 && half_h > 0.0 {
            let flat = vec3<f32>(body.x - origin.x, 0.0, body.z - origin.z);
            if dot(flat, flat) > 1.0e-8 {
                let n = normalize(vec3<f32>(-flat.x, 0.0, -flat.z));
                let denom = dot(dir, n);
                if abs(denom) > 1.0e-6 {
                    let t = dot(body.xyz - origin, n) / denom;
                    if t > 1.0e-3 && t < best_t {
                        let point = origin + dir * t;
                        let tangent = vec3<f32>(-n.z, 0.0, n.x);
                        let local_x = dot(point - body.xyz, tangent);
                        let local_y = point.y - body.y;
                        if abs(local_x) <= half_w && abs(local_y) <= half_h {
                            best_t = t;
                            found = 1u;
                            albedo = extra.yzw;
                            normal = n;
                            height = point.y;
                        }
                    }
                }
            }
        }
    }

    var coverage = 0.0;
    var depth = u.center_radius.w;
    if found == 1u {
        depth = best_t;
        if best_t >= u.center_radius.w {
            coverage = 1.0;
        }
    }
    albedo_cov[index] = vec4<f32>(albedo, coverage);
    normal_depth[index] = vec4<f32>(normal, depth);
    heights[index] = height;
}
