// SPDX-License-Identifier: MPL-2.0
// The camera wind volume (spec 141 § 5.2, ADR-11450): one invocation per cell evaluates the wind
// field at the cell's grid point from the per-tick constants of the CPU mirror
// (`regia_scene::wind_field::WindFrame::pack`) and writes `vec4(velocity, turbulence)` into the
// cell's toroidal slot. Every formula and its evaluation order follow
// `regia_scene/src/wind_field.rs`; change both together (`wind_volume_matches_mirror`).

@group(0) @binding(0) var<storage, read> params: array<u32>;
// The maps (`WindField::pack_maps`): roughness cells, then the shelter table's ground heights and
// entries, then the canopy heights and attenuations (offsets in the maps header, ADR-11116).
@group(0) @binding(1) var<storage, read> roughness: array<f32>;
// dims.xyz, 0 | origin cell.xyz (i32 bits), 0 | cell size (f32 bits), 0, 0, 0
@group(0) @binding(2) var<storage, read> grid: array<u32>;
@group(0) @binding(3) var<storage, read_write> cells: array<vec4<f32>>;

const OCTAVE_BASE: u32 = 16u;
const OCTAVE_WORDS: u32 = 16u;
const GUST_BASE: u32 = 64u;
const GUST_WORDS: u32 = 12u;
const SOURCE_BASE: u32 = 160u;
const SOURCE_WORDS: u32 = 16u;
const MAPS_BASE: u32 = 1184u;
const SECTORS: u32 = 16u;
const ENTRY_FLOATS: u32 = 5u;
const QUIET_SPEED: f32 = 0.35;
const QUIET_END_H: f32 = 5.0;
const RECOVERY_H: f32 = 8.0;
const WAKE_MAX: f32 = 1.5;
const HILL_MAX: f32 = 0.6;
const MIN_SPEED: f32 = 0.1;
const NOISE_MASK: u32 = 1023u;
const REFERENCE_HEIGHT: f32 = 10.0;
const SOUND_SPEED: f32 = 343.0;
const BLAST_TAIL_PHASES: f32 = 4.0;

fn pf(i: u32) -> f32 {
    return bitcast<f32>(params[i]);
}

fn lowbias32(x0: u32) -> u32 {
    var x = x0;
    x = x ^ (x >> 16u);
    x = x * 0x7feb352du;
    x = x ^ (x >> 15u);
    x = x * 0x846ca68bu;
    x = x ^ (x >> 16u);
    return x;
}

fn lattice(ix: i32, iy: i32, iz: i32, key: u32) -> f32 {
    let hx = bitcast<u32>(ix) & NOISE_MASK;
    let hy = bitcast<u32>(iy) & NOISE_MASK;
    let hz = bitcast<u32>(iz) & NOISE_MASK;
    let h = lowbias32(hx ^ lowbias32(hy ^ lowbias32(hz ^ key)));
    return f32(h >> 8u) * (2.0 / 16777216.0) - 1.0;
}

fn fade(t: f32) -> vec2<f32> {
    let u = t * t * t * (t * (t * 6.0 - 15.0) + 10.0);
    let du = 30.0 * t * t * (t * (t - 2.0) + 1.0);
    return vec2<f32>(u, du);
}

// `shift`: the octave's whole-lattice offset, added to the lattice indices exactly (ADR-11142).
fn noise_gradient(q: vec3<f32>, shift: vec3<i32>, key: u32) -> vec3<f32> {
    let f = floor(q);
    let i = vec3<i32>(f) + shift;
    let fx = fade(q.x - f.x);
    let fy = fade(q.y - f.y);
    let fz = fade(q.z - f.z);
    let ux = fx.x;
    let uy = fy.x;
    let uz = fz.x;
    let c000 = lattice(i.x, i.y, i.z, key);
    let c100 = lattice(i.x + 1, i.y, i.z, key);
    let c010 = lattice(i.x, i.y + 1, i.z, key);
    let c110 = lattice(i.x + 1, i.y + 1, i.z, key);
    let c001 = lattice(i.x, i.y, i.z + 1, key);
    let c101 = lattice(i.x + 1, i.y, i.z + 1, key);
    let c011 = lattice(i.x, i.y + 1, i.z + 1, key);
    let c111 = lattice(i.x + 1, i.y + 1, i.z + 1, key);
    let k1 = c100 - c000;
    let k2 = c010 - c000;
    let k3 = c001 - c000;
    let k4 = c000 - c100 - c010 + c110;
    let k5 = c000 - c010 - c001 + c011;
    let k6 = c000 - c100 - c001 + c101;
    let k7 = -c000 + c100 + c010 - c110 + c001 - c101 - c011 + c111;
    return vec3<f32>(
        fx.y * (k1 + k4 * uy + k6 * uz + k7 * uy * uz),
        fy.y * (k2 + k5 * uz + k4 * ux + k7 * uz * ux),
        fz.y * (k3 + k6 * ux + k5 * uy + k7 * ux * uy),
    );
}

fn turbulence_unit(p: vec3<f32>) -> vec3<f32> {
    var sum = vec3<f32>(0.0);
    for (var o = 0u; o < 3u; o = o + 1u) {
        let b = OCTAVE_BASE + o * OCTAVE_WORDS;
        let inv = pf(b);
        let w = pf(b + 1u);
        let blend = pf(b + 2u);
        let q = vec3<f32>(p.x * inv + pf(b + 4u), p.y * inv + pf(b + 5u), p.z * inv + pf(b + 6u));
        let s = vec3<i32>(bitcast<i32>(params[b + 3u]), bitcast<i32>(params[b + 7u]), bitcast<i32>(params[b + 14u]));
        let wa = 1.0 - blend;
        let g0 = noise_gradient(q, s, params[b + 8u]) * wa + noise_gradient(q, s, params[b + 11u]) * blend;
        let g1 = noise_gradient(q, s, params[b + 9u]) * wa + noise_gradient(q, s, params[b + 12u]) * blend;
        let g2 = noise_gradient(q, s, params[b + 10u]) * wa + noise_gradient(q, s, params[b + 13u]) * blend;
        let curl = vec3<f32>(g2.y - g1.z, g0.z - g2.x, g1.x - g0.y);
        sum = sum + curl * w;
    }
    return sum;
}

fn z0_at(x: f32, z: f32) -> f32 {
    let w = params[12];
    let d = params[13];
    if (w == 0u || d == 0u) {
        return pf(7u);
    }
    let cx = floor((x - pf(8u)) / pf(10u));
    let cz = floor((z - pf(9u)) / pf(10u));
    if (!(cx >= 0.0 && cz >= 0.0 && cx < f32(w) && cz < f32(d))) {
        return pf(7u);
    }
    return roughness[u32(cz) * w + u32(cx)];
}

fn log_law(height: f32, z0: f32, denom: f32) -> f32 {
    if (height > z0) {
        return log(height / z0) / denom;
    }
    return 0.0;
}

fn profile_factor(z: f32, z0: f32, canopy_h: f32, a: f32) -> f32 {
    let denom = log(REFERENCE_HEIGHT / z0);
    if (canopy_h > z0 && z < canopy_h) {
        return log_law(canopy_h, z0, denom) * exp(a * (z / canopy_h - 1.0));
    }
    return log_law(z, z0, denom);
}

fn gust_envelope(b: u32, x: f32, z: f32) -> f32 {
    let dx = x - pf(b);
    let dz = z - pf(b + 1u);
    let dirx = pf(b + 2u);
    let dirz = pf(b + 3u);
    let along = dx * dirx + dz * dirz;
    let across = dx * dirz - dz * dirx;
    let behind = pf(b + 4u) - along;
    if (!(behind > 0.0)) {
        return 0.0;
    }
    let rise = pf(b + 6u);
    var shape: f32;
    if (behind < rise) {
        let s = behind / rise;
        shape = s * s * (3.0 - 2.0 * s);
    } else {
        shape = exp(-(behind - rise) / pf(b + 7u));
    }
    let r = across / pf(b + 5u);
    return shape * exp(-0.5 * r * r);
}

fn blast_overpressure_ratio(z_in: f32) -> f32 {
    let z = clamp(z_in, 0.05, 10000.0);
    let a = z / 4.5;
    let b = z / 0.048;
    let c = z / 0.32;
    let d = z / 1.35;
    return 808.0 * (1.0 + a * a) / sqrt((1.0 + b * b) * (1.0 + c * c) * (1.0 + d * d));
}

fn blast_peak_wind(z: f32) -> f32 {
    let r = blast_overpressure_ratio(z);
    return (SOUND_SPEED * r / 1.4) / sqrt(1.0 + 2.4 * r / 2.8);
}

fn blast_duration_ms(z_in: f32) -> f32 {
    let z = clamp(z_in, 0.05, 400.0);
    let a = z / 0.54;
    let a2 = a * a;
    let a4 = a2 * a2;
    let a10 = a4 * a4 * a2;
    let b = z / 0.02;
    let c = z / 0.74;
    let c2 = c * c;
    let d = z / 6.9;
    return 980.0 * (1.0 + a10) / ((1.0 + b * b * b) * (1.0 + c2 * c2 * c2) * sqrt(1.0 + d * d));
}

// 1 / M of a blast front at distance r (Rankine-Hugoniot).
fn blast_front_slowness(r: f32, cbrt: f32) -> f32 {
    return 1.0 / sqrt(1.0 + 2.4 * blast_overpressure_ratio(r / cbrt) / 2.8);
}

// Seconds a decaying front took from dist to radius: the CPU mirror's three-point Gauss-Legendre.
fn decaying_front_seconds(dist: f32, radius: f32, cbrt: f32) -> f32 {
    let mid = 0.5 * (dist + radius);
    let half = 0.5 * (radius - dist);
    let offset = 0.7745967 * half;
    let sum = 5.0 * blast_front_slowness(mid - offset, cbrt) + 8.0 * blast_front_slowness(mid, cbrt)
        + 5.0 * blast_front_slowness(mid + offset, cbrt);
    return half * sum / 9.0 / SOUND_SPEED;
}

fn soft_inside(d: f32, edge: f32, soft: f32) -> f32 {
    if (d <= edge - soft) {
        return 1.0;
    }
    if (d >= edge) {
        return 0.0;
    }
    let s = (edge - d) / soft;
    return s * s * (3.0 - 2.0 * s);
}

fn source_velocity(b: u32, p: vec3<f32>, ground: f32) -> vec3<f32> {
    let kind = params[b];
    let r = vec3<f32>(p.x - pf(b + 1u), p.y - pf(b + 2u), p.z - pf(b + 3u));
    let a0 = pf(b + 4u);
    let a1 = pf(b + 5u);
    let a2 = pf(b + 6u);
    let a3 = pf(b + 7u);
    let a4 = pf(b + 8u);
    let a5 = pf(b + 9u);
    let a6 = pf(b + 10u);
    switch kind {
        case 0u: {
            let dist = sqrt(r.x * r.x + r.y * r.y + r.z * r.z);
            let behind = a0 - dist;
            if (!(behind >= 0.0) || dist < 1.0e-3) {
                return vec3<f32>(0.0);
            }
            let scaled = dist / a2;
            let peak = blast_peak_wind(scaled);
            // a4 is the shortest positive phase of a decaying front, 0 for a constant speed.
            let t_plus = max(max(blast_duration_ms(scaled) * a2 * 1.0e-3 * a3, 1.0e-4), a4);
            var x = behind / a1 / t_plus;
            if (a4 > 0.0 && behind / a1 <= 32.0 * t_plus) {
                x = decaying_front_seconds(dist, a0, a2) / t_plus;
            }
            if (x > BLAST_TAIL_PHASES) {
                return vec3<f32>(0.0);
            }
            let u = peak * (1.0 - x) * exp(-x) / dist;
            return vec3<f32>(r.x * u, r.y * u, r.z * u);
        }
        case 1u: {
            let vi = a0;
            let radius = a1;
            let below = -r.y;
            if (!(below > 0.0)) {
                return vec3<f32>(0.0);
            }
            let rho = sqrt(r.x * r.x + r.z * r.z);
            let height = p.y - ground;
            let g = clamp(1.0 - height / radius, 0.0, 1.0);
            var column = 0.0;
            if (rho < radius) {
                column = soft_inside(rho, radius, 0.1 * radius);
            }
            let down = -vi * column * (1.0 - g);
            var radial = 0.0;
            if (rho > 1.0e-3 && g > 0.0) {
                var jet: f32;
                if (rho < radius) {
                    jet = rho / radius;
                } else {
                    jet = (radius / rho) * exp(-(rho - radius) / (4.0 * radius));
                }
                radial = vi * jet * g / rho;
            }
            return vec3<f32>(r.x * radial, down, r.z * radial);
        }
        case 2u: {
            let v = vec3<f32>(a0, a1, a2);
            let rb = a3;
            let inv_speed = a4;
            let along = (r.x * v.x + r.y * v.y + r.z * v.z) * inv_speed;
            let d2 = max(r.x * r.x + r.y * r.y + r.z * r.z - along * along, 0.0);
            var k: f32;
            if (along >= 0.0) {
                k = 0.5 * exp(-along / rb) * exp(-d2 / (rb * rb));
            } else {
                let spread = rb * (1.0 - along / (5.0 * rb));
                k = 0.6 * exp(along / (10.0 * rb)) * exp(-d2 / (spread * spread));
            }
            return vec3<f32>(v.x * k, v.y * k, v.z * k);
        }
        case 3u: {
            let v = vec3<f32>(a0, a1, a2);
            let len_m = a3;
            let radius = a4;
            let soft = a5;
            let inv_speed = a6;
            let along = (r.x * v.x + r.y * v.y + r.z * v.z) * inv_speed;
            let d2 = max(r.x * r.x + r.y * r.y + r.z * r.z - along * along, 0.0);
            let k = soft_inside(-along, 0.0, min(soft, len_m))
                * soft_inside(along, len_m, min(soft, len_m))
                * soft_inside(sqrt(d2), radius, min(soft, radius));
            return vec3<f32>(v.x * k, v.y * k, v.z * k);
        }
        case 4u: {
            let ax = vec3<f32>(a0, a1, a2);
            let core = a3;
            let vmax = a4;
            let radius = a5;
            let half_h = a6;
            let along = r.x * ax.x + r.y * ax.y + r.z * ax.z;
            let perp = vec3<f32>(r.x - ax.x * along, r.y - ax.y * along, r.z - ax.z * along);
            let rho = sqrt(perp.x * perp.x + perp.y * perp.y + perp.z * perp.z);
            if (rho < 1.0e-4) {
                return vec3<f32>(0.0);
            }
            var speed: f32;
            if (rho < core) {
                speed = vmax * rho / core;
            } else {
                speed = vmax * core / rho;
            }
            let k = speed * soft_inside(rho, radius, 0.2 * radius) * soft_inside(abs(along), half_h, 0.2 * half_h) / rho;
            return vec3<f32>(
                (ax.y * perp.z - ax.z * perp.y) * k,
                (ax.z * perp.x - ax.x * perp.z) * k,
                (ax.x * perp.y - ax.y * perp.x) * k,
            );
        }
        case 5u: {
            let strength = a0;
            let radius = a1;
            let dist = sqrt(r.x * r.x + r.y * r.y + r.z * r.z);
            if (!(dist > 1.0e-3 && dist < radius)) {
                return vec3<f32>(0.0);
            }
            let f = 1.0 - dist / radius;
            let k = strength * f * f / dist;
            return vec3<f32>(r.x * k, r.y * k, r.z * k);
        }
        default: {}
    }
    return vec3<f32>(0.0);
}

// The four shelter cells around (x, z) and their bilinear weights; `w.x < 0` outside the table.
struct Corners {
    cells: vec4<u32>,
    w: vec4<f32>,
}

fn shelter_corners(x: f32, z: f32) -> Corners {
    var out: Corners;
    out.cells = vec4<u32>(0u);
    out.w = vec4<f32>(-1.0, 0.0, 0.0, 0.0);
    let w = params[MAPS_BASE];
    let d = params[MAPS_BASE + 1u];
    if (w == 0u || d == 0u) {
        return out;
    }
    let cell = pf(MAPS_BASE + 6u);
    let gx = (x - pf(MAPS_BASE + 4u)) / cell;
    let gz = (z - pf(MAPS_BASE + 5u)) / cell;
    if (!(gx >= 0.0 && gz >= 0.0 && gx < f32(w) && gz < f32(d))) {
        return out;
    }
    let fx = clamp(gx - 0.5, 0.0, f32(w - 1u));
    let fz = clamp(gz - 0.5, 0.0, f32(d - 1u));
    let x0 = u32(floor(fx));
    let z0 = u32(floor(fz));
    let x1 = min(x0 + 1u, w - 1u);
    let z1 = min(z0 + 1u, d - 1u);
    let tx = fx - f32(x0);
    let tz = fz - f32(z0);
    out.cells = vec4<u32>(z0 * w + x0, z0 * w + x1, z1 * w + x0, z1 * w + x1);
    out.w = vec4<f32>((1.0 - tx) * (1.0 - tz), tx * (1.0 - tz), (1.0 - tx) * tz, tx * tz);
    return out;
}

fn ground_at(c: Corners) -> f32 {
    if (c.w.x < 0.0) {
        return pf(4u);
    }
    let base = params[MAPS_BASE + 8u];
    var g = 0.0;
    g = g + roughness[base + c.cells.x] * c.w.x;
    g = g + roughness[base + c.cells.y] * c.w.y;
    g = g + roughness[base + c.cells.z] * c.w.z;
    g = g + roughness[base + c.cells.w] * c.w.w;
    return g;
}

// Canopy (height, attenuation): the map's cell, or the scalar canopy outside it.
fn canopy_at(x: f32, z: f32) -> vec2<f32> {
    let w = params[MAPS_BASE + 10u];
    let d = params[MAPS_BASE + 11u];
    if (w == 0u || d == 0u) {
        return vec2<f32>(pf(5u), pf(6u));
    }
    let cell = pf(MAPS_BASE + 14u);
    let cx = floor((x - pf(MAPS_BASE + 12u)) / cell);
    let cz = floor((z - pf(MAPS_BASE + 13u)) / cell);
    if (!(cx >= 0.0 && cz >= 0.0 && cx < f32(w) && cz < f32(d))) {
        return vec2<f32>(pf(5u), pf(6u));
    }
    let i = u32(cz) * w + u32(cx);
    let base = params[MAPS_BASE + 15u];
    return vec2<f32>(roughness[base + i], roughness[base + w * d + i]);
}

fn smooth01(e0: f32, e1: f32, x: f32) -> f32 {
    let t = clamp((x - e0) / (e1 - e0), 0.0, 1.0);
    return t * t * (3.0 - 2.0 * t);
}

fn windbreak_speed(r: f32) -> f32 {
    if (!(r > 0.0)) {
        return 1.0;
    }
    if (r <= QUIET_END_H) {
        return QUIET_SPEED;
    }
    return 1.0 - (1.0 - QUIET_SPEED) * exp(-(r - QUIET_END_H) / RECOVERY_H);
}

fn wake_shape(r: f32) -> f32 {
    if (!(r > 0.0)) {
        return 0.0;
    }
    if (r <= 8.0) {
        return 1.0;
    }
    return exp(-(r - 8.0) / 8.0);
}

fn entry_factors(cell: u32, sector: u32, z_rel: f32) -> vec2<f32> {
    let e = params[MAPS_BASE + 9u] + (cell * SECTORS + sector) * ENTRY_FLOATS;
    let o = roughness[e];
    let h = roughness[e + 1u];
    let solidity = roughness[e + 2u];
    let hill = roughness[e + 3u];
    let l_half = roughness[e + 4u];
    var speed = 1.0;
    var wake = 1.0;
    if (o > 0.0 && h > 0.0) {
        let r = 1.0 / o;
        let fade = 1.0 - smooth01(h, 2.0 * h, z_rel);
        let k = fade * solidity;
        speed = 1.0 - (1.0 - windbreak_speed(r)) * k;
        wake = 1.0 + (WAKE_MAX - 1.0) * wake_shape(r) * k;
    }
    if (hill > 0.0 && l_half > 0.0) {
        speed = speed * (1.0 + hill * exp(-z_rel / (0.5 * l_half)));
    }
    return vec2<f32>(speed, wake);
}

fn shelter_one(cell: u32, weight: f32, z_rel: f32) -> vec2<f32> {
    let s0 = params[MAPS_BASE + 2u];
    let s1 = params[MAPS_BASE + 3u];
    let t = pf(MAPS_BASE + 7u);
    let a = entry_factors(cell, s0, z_rel);
    let b = entry_factors(cell, s1, z_rel);
    return vec2<f32>((a.x * (1.0 - t) + b.x * t) * weight, (a.y * (1.0 - t) + b.y * t) * weight);
}

// (speed, wake) shelter factors: the two sectors around the mean wind and the four cells around
// the point, in `WindShelter::factors`' order.
fn shelter_factors(c: Corners, z_rel: f32) -> vec2<f32> {
    if (c.w.x < 0.0) {
        return vec2<f32>(1.0, 1.0);
    }
    var acc = vec2<f32>(0.0, 0.0);
    acc = acc + shelter_one(c.cells.x, c.w.x, z_rel);
    acc = acc + shelter_one(c.cells.y, c.w.y, z_rel);
    acc = acc + shelter_one(c.cells.z, c.w.z, z_rel);
    acc = acc + shelter_one(c.cells.w, c.w.w, z_rel);
    return vec2<f32>(clamp(acc.x, MIN_SPEED, 1.0 + HILL_MAX), clamp(acc.y, 1.0, WAKE_MAX));
}

fn sample_field(p: vec3<f32>) -> vec4<f32> {
    if (params[3] != 0u) {
        return vec4<f32>(0.0);
    }
    let corners = shelter_corners(p.x, p.z);
    let ground = ground_at(corners);
    let z = p.y - ground;
    if (!(z > 0.0)) {
        return vec4<f32>(0.0);
    }
    let z0 = z0_at(p.x, p.z);
    let canopy = canopy_at(p.x, p.z);
    let profile = profile_factor(z, z0, canopy.x, canopy.y);
    // Sheltering (spec 141 § 5.3, ADR-11116).
    let sw = shelter_factors(corners, z);
    let shelter = sw.x;
    let wake = sw.y;
    let k = profile * shelter;
    var v = vec3<f32>(pf(0u) * k, 0.0, pf(1u) * k);
    let sigma = pf(2u) * wake;
    if (sigma > 0.0) {
        let t = turbulence_unit(p);
        v = vec3<f32>(v.x + t.x * sigma, v.y + t.y * sigma, v.z + t.z * sigma);
    }
    let gusts = params[14];
    for (var i = 0u; i < gusts; i = i + 1u) {
        let b = GUST_BASE + i * GUST_WORDS;
        let e = gust_envelope(b, p.x, p.z);
        let s = pf(b + 8u) * e * k;
        v.x = v.x + pf(b + 2u) * s;
        v.z = v.z + pf(b + 3u) * s;
    }
    let sources = params[15];
    for (var i = 0u; i < sources; i = i + 1u) {
        v = v + source_velocity(SOURCE_BASE + i * SOURCE_WORDS, p, ground);
    }
    return vec4<f32>(v, sigma);
}

@compute @workgroup_size(64)
fn cs_wind_volume(@builtin(global_invocation_id) gid: vec3<u32>) {
    let n = vec3<u32>(grid[0], grid[1], grid[2]);
    let total = n.x * n.y * n.z;
    let i = gid.x;
    if (i >= total) {
        return;
    }
    let lc = vec3<i32>(vec3<u32>(i % n.x, (i / n.x) % n.y, i / (n.x * n.y)));
    let origin = vec3<i32>(bitcast<i32>(grid[4]), bitcast<i32>(grid[5]), bitcast<i32>(grid[6]));
    let cell_m = bitcast<f32>(grid[8]);
    let world = origin + lc;
    let p = vec3<f32>(f32(world.x) * cell_m, f32(world.y) * cell_m, f32(world.z) * cell_m);
    let ni = vec3<i32>(n);
    let slot = ((world % ni) + ni) % ni;
    let index = u32(slot.x) + n.x * (u32(slot.y) + n.y * u32(slot.z));
    cells[index] = sample_field(p);
}
