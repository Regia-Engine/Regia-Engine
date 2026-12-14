// SPDX-License-Identifier: MPL-2.0
#define_import_path regia::forward::capsule_shading
// (Not `capsules`: naga_oil reads a bare identifier named like an imported module's last segment
// as that module, and the frame uniform has a `capsules` field.)

// Capsule occlusion of the indirect light (ADR-11270, `capsule_occlusion.rs` is the CPU mirror and
// its unit tests hold the derivation): the fraction of the cosine-weighted hemisphere around `n`
// at `p` that one capsule blocks. The forward passes multiply the per-capsule visibilities of the
// characters near a pixel (`lab_forward.wgsl` and `forward_mobile.wgsl` `capsule_visibility`).
//
// A capsule is a cylinder band plus two half-sphere caps. The band is integrated over the angle
// `phi` the segment subtends from `p` (a straight line's directions sweep one great circle, so
// `phi` steps are even in solid angle); at each step the cylinder's cross-section spans the
// latitude band ±asin(r / ρ), whose cosine-weighted measure has the closed form in
// `capsule_band_slice`, clipped at the receiver's horizon. Each cap is half of the sphere's exact
// form factor (`capsule_sphere_blocked`), and the result is never below the nearest sphere's
// (the capsule contains it).

// Band steps over the subtended angle (`BAND_STEPS`).
const CAPSULE_BAND_STEPS: u32 = 8u;
// Full occlusion out to this many radii from the segment, none past `CAPSULE_CUTOFF_RADII`
// (`CAPSULE_FULL_RADII`, `CAPSULE_CUTOFF_RADII`).
const CAPSULE_FULL_RADII: f32 = 4.0;
const CAPSULE_CUTOFF_RADII: f32 = 6.0;
const CAPSULE_PI: f32 = 3.14159265358979;
const CAPSULE_HALF_PI: f32 = 1.57079632679490;

// Exact form factor of a sphere from a receiver whose normal is at cosine `c` from the sphere's
// centre, `x` = r / d: x²·c above the horizon, 0 below, and the partial-visibility expression of
// the plane-element-to-sphere factor across it (`sphere_blocked`).
fn capsule_sphere_blocked(c: f32, x: f32) -> f32 {
    if (x >= 1.0) {
        return 1.0;
    }
    if (c >= x) {
        return x * x * c;
    }
    if (c <= -x) {
        return 0.0;
    }
    let h2 = 1.0 / (x * x);
    let s = sqrt(max(1.0 - c * c, 1e-12));
    let sq = sqrt(h2 - 1.0);
    let a = asin(clamp(sq / (sqrt(h2) * s), -1.0, 1.0));
    let b = acos(clamp(-sq * c / s, -1.0, 1.0));
    let f = 0.5 - a / CAPSULE_PI + (c * b - sq * sqrt(max(1.0 - h2 * c * c, 0.0))) / (CAPSULE_PI * h2);
    return clamp(f, 0.0, 1.0);
}

// The form factor of the sphere of radius `r` centred `to_c` from the receiver (`sphere_at`).
fn capsule_sphere_at(to_c: vec3<f32>, n: vec3<f32>, r: f32) -> f32 {
    let d = length(to_c);
    if (d <= r) {
        return 1.0;
    }
    return capsule_sphere_blocked(dot(n, to_c) / d, r / d);
}

// ∫ cos ψ · max(0, A cos ψ + B sin ψ) dψ over ψ ∈ [−ψm, ψm] (`band_slice`).
fn capsule_band_slice(a: f32, b: f32, psi_m: f32) -> f32 {
    let delta = atan2(b, a);
    let lo = max(-psi_m, delta - CAPSULE_HALF_PI);
    let hi = min(psi_m, delta + CAPSULE_HALF_PI);
    if (hi <= lo) {
        return 0.0;
    }
    let ch = cos(hi);
    let cl = cos(lo);
    let fh = a * (0.5 * hi + 0.25 * sin(2.0 * hi)) - 0.5 * b * ch * ch;
    let fl = a * (0.5 * lo + 0.25 * sin(2.0 * lo)) - 0.5 * b * cl * cl;
    return fh - fl;
}

// Blocked fraction of the cosine-weighted hemisphere around `n` at `p` for the capsule `a`–`b` of
// radius `r`, without the distance fade (`capsule_blocked`).
fn capsule_blocked(p: vec3<f32>, n: vec3<f32>, a: vec3<f32>, b: vec3<f32>, r: f32) -> f32 {
    let ab = b - a;
    let len2 = dot(ab, ab);
    let t = select(0.0, clamp(dot(p - a, ab) / len2, 0.0, 1.0), len2 > 1e-12);
    let nearest = capsule_sphere_at(a + ab * t - p, n, r);
    let len = sqrt(len2);
    if (len < 1e-6) {
        return nearest;
    }
    let u = ab / len;
    let s0 = dot(p - a, u);
    let hv = a + u * s0 - p;
    let h = length(hv);
    if (h <= r) {
        return select(nearest, 1.0, s0 >= 0.0 && s0 <= len);
    }
    let eh = hv / h;
    let bn = dot(n, cross(eh, u));
    let pa = atan2(-s0, h);
    let pb = atan2(len - s0, h);
    let dphi = (pb - pa) / f32(CAPSULE_BAND_STEPS);
    var band = 0.0;
    for (var k = 0u; k < CAPSULE_BAND_STEPS; k = k + 1u) {
        let ph = pa + dphi * (f32(k) + 0.5);
        let w = cos(ph) * eh + sin(ph) * u;
        let x = min(r * cos(ph) / h, 1.0);
        band = band + capsule_band_slice(dot(n, w), bn, asin(x));
    }
    band = band * dphi / CAPSULE_PI;
    let caps = 0.5 * (capsule_sphere_at(a - p, n, r) + capsule_sphere_at(b - p, n, r));
    return clamp(max(nearest, band + caps), 0.0, 1.0);
}

// The fade of a capsule's occlusion with the receiver's distance `d` from its segment: 1 out to
// `CAPSULE_FULL_RADII` radii, 0 from `CAPSULE_CUTOFF_RADII` (smooth in between; `distance_fade`).
fn capsule_distance_fade(d: f32, r: f32) -> f32 {
    let t = clamp((CAPSULE_CUTOFF_RADII * r - d) / ((CAPSULE_CUTOFF_RADII - CAPSULE_FULL_RADII) * r), 0.0, 1.0);
    return t * t * (3.0 - 2.0 * t);
}

// Visibility (1 open) of the hemisphere at `p` under one capsule, faded by distance
// (`capsule_visibility_one`).
fn capsule_occlusion(p: vec3<f32>, n: vec3<f32>, a: vec3<f32>, b: vec3<f32>, r: f32) -> f32 {
    let ab = b - a;
    let len2 = dot(ab, ab);
    let t = select(0.0, clamp(dot(p - a, ab) / len2, 0.0, 1.0), len2 > 1e-12);
    let fade = capsule_distance_fade(length(a + ab * t - p), r);
    if (fade <= 0.0) {
        return 1.0;
    }
    return 1.0 - fade * capsule_blocked(p, n, a, b, r);
}
