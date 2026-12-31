// SPDX-License-Identifier: MPL-2.0
//! CPU model of the probes' crease gradients (ADR-10722; `ddgi_common.wgsl` `ddgi_crease_lateral`,
//! `ddgi_blend.wgsl` `blend_crease_lateral`).
//!
//! Each probe of the finest cascade holds, per crease texel (ADR-5552), running sums of the crease's light at the
//! crease point and half a spacing along the crease line both ways, estimated from the probe's own rays reprojected
//! by their hits (after Ward and Heckbert, "Irradiance Gradients", Eurographics Rendering Workshop 1992: the change of
//! the irradiance with the point, from the same samples and their hit distances). The lookup lets each crease's light
//! fall off toward a point along its line by the ratio of the means, a one-sided gradient in the log of the light,
//! never above the crease point's.
//!
//! This module mirrors the shaders' arithmetic on the CPU, so a test can put a light edge across a crease beside a
//! probe and compare the blend between two probes with and without the gradients against the light along the
//! crease. Original code; the tests pin the shader constants it mirrors.

/// How far along the crease line its lateral values stand, probe spacings (`DDGI_GRAD_STEP`).
pub(crate) const GRAD_STEP: f32 = 0.5;
/// The smallest ratio a lateral value may hold is its inverse (`DDGI_GRAD_RATIO_MAX`).
pub(crate) const GRAD_RATIO_MAX: f32 = 4.0;
/// The cap of a hit's gain in a lateral estimate (`DDGI_GRAD_HIT_GAIN_MAX`).
pub(crate) const GRAD_HIT_GAIN_MAX: f32 = 64.0;
/// The cap of a hit's gain in a surface or crease texel (`DDGI_SURFACE_GAIN_MAX`).
pub(crate) const SURFACE_GAIN_MAX: f32 = 8.0;
/// How far a crease point stands from the surface beside it, spacings (`DDGI_CREASE_CLEARANCE`).
pub(crate) const CREASE_CLEARANCE: f32 = 0.08;

fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

/// `ddgi_blend.wgsl` `surface_weight_capped`: the weight of a ray's hit (direction `dir` from the probe, `t` metres
/// away, surface normal `m`) in the irradiance at the point `rel` from the probe on a surface facing `axis`: the
/// cosine there times the hit's solid angle from there over its solid angle from the probe, capped at `cap`.
pub(crate) fn surface_weight(
    dir: [f32; 3],
    t: f32,
    m: [f32; 3],
    rel: [f32; 3],
    axis: [f32; 3],
    cap: f32,
) -> f32 {
    let h = [dir[0] * t - rel[0], dir[1] * t - rel[1], dir[2] * t - rel[2]];
    let len2 = dot(h, h).max(1e-8);
    let inv = len2.sqrt().recip();
    let hn = [h[0] * inv, h[1] * inv, h[2] * inv];
    let cosine = dot(hn, axis);
    let facing = -dot(m, hn);
    if cosine <= 0.0 || facing <= 0.0 {
        return 0.0;
    }
    let gain = (t * t / len2) * (facing / (-dot(m, dir)).max(0.05));
    cosine * gain.min(cap)
}

/// `ddgi_common.wgsl` `ddgi_crease_lateral`'s ratio of the means: (lateral + eps) / (center + eps), bounded by
/// [`GRAD_RATIO_MAX`] either way (the lookup then takes it no higher than 1).
pub(crate) fn lateral_ratio(lateral: [f32; 3], center: [f32; 3]) -> [f32; 3] {
    let eps = 0.02 * center[0].max(center[1]).max(center[2]) + 1e-6;
    std::array::from_fn(|i| {
        ((lateral[i].max(0.0) + eps) / (center[i].max(0.0) + eps)).clamp(1.0 / GRAD_RATIO_MAX, GRAD_RATIO_MAX)
    })
}

/// `ddgi_common.wgsl` `ddgi_crease_lateral`: what a crease's value is multiplied by at a point `u` metres along its
/// line toward the side whose stored ratio is `ratio`, for probe spacing `s` and gradient strength `strength`: the
/// ratio, never over 1, to the power strength · |u| / step, no further than the step.
pub(crate) fn crease_falloff(ratio: [f32; 3], u: f32, s: f32, strength: f32) -> [f32; 3] {
    if u == 0.0 {
        return [1.0; 3];
    }
    let k = strength / (GRAD_STEP * s);
    std::array::from_fn(|i| {
        (ratio[i].clamp(1.0 / GRAD_RATIO_MAX, 1.0).log2() * (u.abs() * k).min(1.0)).exp2()
    })
}

/// The lookup's blend of two probes' values between them (`ddgi_sample.wgsl`: each face summed as its cube root,
/// `ddgi_blend_root`, then cubed): `f` of the way from `a` to `b`.
pub(crate) fn root_blend(a: f32, b: f32, f: f32) -> f32 {
    ((1.0 - f) * a.max(0.0).cbrt() + f * b.max(0.0).cbrt()).powi(3)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Spherical Fibonacci direction `i` of `n` (`ddgi_common.wgsl` `ddgi_ray_dir` without the frame's rotation).
    fn fib(i: u32, n: u32) -> [f32; 3] {
        let z = 1.0 - (2.0 * i as f32 + 1.0) / n as f32;
        let r = (1.0 - z * z).max(0.0).sqrt();
        let phi = 2.399_963_2 * i as f32;
        [r * phi.cos(), r * phi.sin(), z]
    }

    /// The model room: a back wall at z = −1.2 (x and y from −1.2 to 1.2 and 0 to 2.4, facing +z) of radiance 1,
    /// with a sunlit strip of radiance `strip` where x < 0.095 and y < 0.66 (the color room's strip at the back
    /// wall's foot, ADR-10706); everything else black, no occluder. A ray from `p` along `d`: (t, radiance) of its
    /// hit, `None` for a miss.
    fn trace(p: [f32; 3], d: [f32; 3], strip: f32) -> Option<(f32, f32)> {
        if d[2] >= 0.0 {
            return None;
        }
        let t = (-1.2 - p[2]) / d[2];
        let (x, y) = (p[0] + d[0] * t, p[1] + d[1] * t);
        if !(-1.2..=1.2).contains(&x) || !(0.0..=2.4).contains(&y) {
            return None;
        }
        Some((t, if x < 0.095 && y < 0.66 { strip } else { 1.0 }))
    }

    const WALL_NORMAL: [f32; 3] = [0.0, 0.0, 1.0];
    const UP: [f32; 3] = [0.0, 1.0, 0.0];
    /// The crease's side: the back wall, toward −z.
    const SIDE: [f32; 3] = [0.0, 0.0, -1.0];
    const RAYS: u32 = 8192;

    /// `ddgi_blend.wgsl` `crease_part` summed for the floor's crease toward the back wall over the rays `dirs` at
    /// `p`, weighed for the point `rel` from it (the hit gain capped at `cap`): (light × weight, weight, the probe's
    /// own cosine weight), a hit past the wall's plane and a miss toward the wall hidden (1 m spacing).
    fn crease_sums(dirs: &[[f32; 3]], p: [f32; 3], rel: [f32; 3], strip: f32, cap: f32) -> (f64, f64, f64) {
        let (mut sum, mut wc_sum, mut w_sum) = (0.0f64, 0.0f64, 0.0f64);
        for &d in dirs {
            let w = dot(UP, d).max(0.0);
            w_sum += f64::from(w);
            match trace(p, d, strip) {
                Some((t, l)) => {
                    let h = [d[0] * t - rel[0], d[1] * t - rel[1], d[2] * t - rel[2]];
                    if dot(h, SIDE) - CREASE_CLEARANCE <= 0.03 {
                        let wc = surface_weight(d, t, WALL_NORMAL, rel, UP, cap);
                        sum += f64::from(l * wc);
                        wc_sum += f64::from(wc);
                    }
                }
                None if dot(d, SIDE) <= 0.05 => wc_sum += f64::from(w),
                None => {}
            }
        }
        (sum, wc_sum, w_sum)
    }

    /// The mean of [`crease_sums`] over `RAYS` spherical Fibonacci rays; `None` with too few rays.
    fn crease_mean(p: [f32; 3], rel: [f32; 3], strip: f32, cap: f32) -> Option<f32> {
        let dirs: Vec<[f32; 3]> = (0..RAYS).map(|i| fib(i, RAYS)).collect();
        let (sum, wc_sum, w_sum) = crease_sums(&dirs, p, rel, strip, cap);
        (wc_sum > 0.2 * w_sum).then(|| (sum / wc_sum) as f32)
    }

    /// The light on the floor's crease at `x` (0.08 m before the back wall), seen from there (the truth).
    fn crease_light(x: f32, strip: f32) -> f32 {
        crease_mean([x, 0.001, -1.12], [0.0; 3], strip, f32::MAX).unwrap_or(0.0)
    }

    /// Two floor probes 1 m apart standing 0.2 m before the back wall (x = 0 and 1, y = 0.12, z = −1: the color
    /// room's (0, 0.12, −1) and (1, 0.12, −1)), each with its crease point toward the wall; the RMS relative error of
    /// the crease's light blended between them against the light along the crease at eleven points from one to
    /// the other, without and with the gradients, and the x = 0 probe's ratio toward +x.
    fn blend_errors(strip: f32, cap: f32) -> (f32, f32, f32) {
        let crease = [0.0, -0.119, -0.12];
        let along = |dx: f32| [crease[0] + dx, crease[1], crease[2]];
        let (a, b) = ([0.0, 0.12, -1.0], [1.0, 0.12, -1.0]);
        let ca = crease_mean(a, crease, strip, cap).unwrap_or(0.0);
        let cb = crease_mean(b, crease, strip, cap).unwrap_or(0.0);
        let la = crease_mean(a, along(GRAD_STEP), strip, cap).unwrap_or(0.0);
        let lb = crease_mean(b, along(-GRAD_STEP), strip, cap).unwrap_or(0.0);
        let (ra, rb) = (lateral_ratio([la; 3], [ca; 3]), lateral_ratio([lb; 3], [cb; 3]));
        let (mut old, mut new) = (0.0f32, 0.0f32);
        for k in 0..=10 {
            let x = k as f32 / 10.0;
            let truth = crease_light(x, strip);
            let plain = root_blend(ca, cb, x);
            let fa = crease_falloff(ra, x, 1.0, 1.0)[0];
            let fb = crease_falloff(rb, x - 1.0, 1.0, 1.0)[0];
            let graded = root_blend(ca * fa, cb * fb, x);
            old += ((plain - truth) / truth).powi(2);
            new += ((graded - truth) / truth).powi(2);
        }
        ((old / 11.0).sqrt(), (new / 11.0).sqrt(), ra[0])
    }

    #[test]
    fn a_light_edge_across_a_crease_is_placed_where_the_rays_saw_it() {
        // The strip ten times as bright as the wall: the x = 0 probe's crease reads 8 times the x = 1 probe's, and the
        // plain blend carries that light half a cell into the shadow (2.7 times the light at x = 0.5). The light half
        // a cell along falls to 0.155 of the crease point's, past the ratio's bound of a quarter, which the estimate
        // reaches.
        let (old, new, ratio) = blend_errors(10.0, GRAD_HIT_GAIN_MAX);
        println!("strip: rms relative error plain {old:.4}, with gradients {new:.4}; ratio {ratio:.3}");
        assert!(old > 1.0, "the model holds the color room's over-read: {old}");
        assert!(
            new < 0.35 * old,
            "the gradients place the edge: {new} against {old}"
        );
        let truth = crease_light(GRAD_STEP, 10.0) / crease_light(0.0, 10.0);
        assert!(truth < 1.0 / GRAD_RATIO_MAX, "{truth}");
        assert!((ratio - 1.0 / GRAD_RATIO_MAX).abs() < 1e-6, "ratio {ratio}");
    }

    #[test]
    fn a_plain_wall_crease_keeps_most_of_its_blend() {
        // No strip: the light along the crease is flat within 1 % for half a cell. The estimate half a cell along
        // reads 2 % low (the hits beside that point the probe saw at a grazing angle carry gains past the cap), so the
        // falloff lowers the crease by up to that much: the blend's error grows from 2.2 to 2.8 %. This is the price
        // of the cap, which keeps the 64-ray updates' noise down; the color room measured it (ADR-10722).
        let (old, new, ratio) = blend_errors(1.0, GRAD_HIT_GAIN_MAX);
        println!("plain: rms relative error plain {old:.4}, with gradients {new:.4}; ratio {ratio:.3}");
        assert!(old < 0.03, "{old}");
        assert!(new < 0.035, "{new}");
        assert!(ratio > 0.96 && ratio <= 1.0, "{ratio}");
    }

    #[test]
    fn the_lateral_estimate_needs_its_own_gain_cap() {
        // At the crease texels' cap of 8 the hits that a point half a spacing along sees head-on, and the probe saw at
        // a grazing angle across the wall, lose weight: a plain wall's crease ratio reads 0.77 for a light that is
        // flat (0.995); at 32, 0.93; at 64, 0.98.
        let (_, _, capped8) = blend_errors(1.0, SURFACE_GAIN_MAX);
        let (_, _, capped32) = blend_errors(1.0, 32.0);
        let (_, _, capped) = blend_errors(1.0, GRAD_HIT_GAIN_MAX);
        println!("plain wall crease ratio: cap 8 {capped8:.3}, cap 32 {capped32:.3}, cap 64 {capped:.3}");
        assert!(capped8 < 0.8, "{capped8}");
        assert!(
            capped32 > capped8 + 0.1 && capped > capped32 + 0.03,
            "{capped8} {capped32} {capped}"
        );
    }

    /// A random rotation from three uniform numbers (Shoemake, "Uniform random rotations", Graphics Gems III), as
    /// the probe update turns its rays each frame.
    fn rotate(d: [f32; 3], u: [f32; 3]) -> [f32; 3] {
        let tau = std::f32::consts::TAU;
        let (a, b) = ((1.0 - u[0]).sqrt(), u[0].sqrt());
        let (x, y, z, w) = (
            a * (tau * u[1]).sin(),
            a * (tau * u[1]).cos(),
            b * (tau * u[2]).sin(),
            b * (tau * u[2]).cos(),
        );
        let m = [
            [
                1.0 - 2.0 * (y * y + z * z),
                2.0 * (x * y - z * w),
                2.0 * (x * z + y * w),
            ],
            [
                2.0 * (x * y + z * w),
                1.0 - 2.0 * (x * x + z * z),
                2.0 * (y * z - x * w),
            ],
            [
                2.0 * (x * z - y * w),
                2.0 * (y * z + x * w),
                1.0 - 2.0 * (x * x + y * y),
            ],
        ];
        std::array::from_fn(|i| dot(m[i], d))
    }

    #[test]
    fn sums_kept_apart_hold_the_ratio_that_a_ratio_of_each_update_loses() {
        // 300 updates of 64 rays each, turned at random, blended with the hysteresis of 0.97: the ratio of a plain
        // wall's crease half a cell along, formed from each update's means and then averaged, reads 0.84 (the rare
        // hit of large gain sits in one update's mean and not the next's); the sums averaged apart and divided at
        // the end read 0.96, near the dense rays' 0.98 (`a_plain_wall_crease_keeps_most_of_its_blend`).
        let (a, crease) = ([0.0, 0.12, -1.0], [0.0, -0.119, -0.12]);
        let lateral = [crease[0] + GRAD_STEP, crease[1], crease[2]];
        let mut seed = 0x9e37_79b9_u32;
        let mut uniform = move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            (seed >> 8) as f32 / (1u32 << 24) as f32
        };
        let (h, mut sums, mut each) = (0.97f64, None::<[f64; 4]>, None::<f64>);
        let (mut kept, mut formed, mut n) = (0.0f64, 0.0f64, 0u32);
        for update in 0..300 {
            let u = [uniform(), uniform(), uniform()];
            let dirs: Vec<[f32; 3]> = (0..64).map(|i| rotate(fib(i, 64), u)).collect();
            let (cs, cw, _) = crease_sums(&dirs, a, crease, 1.0, GRAD_HIT_GAIN_MAX);
            let (ls, lw, _) = crease_sums(&dirs, a, lateral, 1.0, GRAD_HIT_GAIN_MAX);
            let fresh = [cs, cw, ls, lw];
            sums = Some(sums.map_or(fresh, |old| {
                std::array::from_fn(|k| h * old[k] + (1.0 - h) * fresh[k])
            }));
            if cw > 0.0 && lw > 0.0 {
                let r = f64::from(lateral_ratio([(ls / lw) as f32; 3], [(cs / cw) as f32; 3])[0]);
                each = Some(each.map_or(r, |old| h * old + (1.0 - h) * r));
            }
            if update >= 100
                && let (Some(s), Some(e)) = (sums, each)
            {
                kept += f64::from(lateral_ratio([(s[2] / s[3]) as f32; 3], [(s[0] / s[1]) as f32; 3])[0]);
                formed += e;
                n += 1;
            }
        }
        let (kept, formed) = (kept / f64::from(n), formed / f64::from(n));
        println!("64-ray updates: ratio of each update {formed:.3}, sums kept apart {kept:.3}");
        assert!(kept > formed + 0.05, "{kept} against {formed}");
        assert!(kept > 0.92 && kept < 1.02, "{kept}");
    }

    #[test]
    fn the_falloff_is_one_sided_bounded_and_never_brightens() {
        assert_eq!(crease_falloff([0.5, 1.0, 2.0], 0.0, 1.0, 1.0), [1.0; 3]);
        // Half the light at the step: half there, the root of a half a quarter of the way, and no further past it.
        let half = crease_falloff([0.5; 3], 0.5, 1.0, 1.0)[0];
        assert!((half - 0.5).abs() < 1e-5, "{half}");
        let quarter = crease_falloff([0.5; 3], 0.25, 1.0, 1.0)[0];
        assert!((quarter - 0.5f32.sqrt()).abs() < 1e-5, "{quarter}");
        assert!((crease_falloff([0.5; 3], 1.0, 1.0, 1.0)[0] - half).abs() < 1e-6);
        // Either way along the line the same rule; a rise is not taken.
        assert_eq!(crease_falloff([2.0; 3], 0.4, 1.0, 1.0), [1.0; 3]);
        assert!((crease_falloff([0.5; 3], -0.5, 1.0, 1.0)[0] - 0.5).abs() < 1e-5);
        // The ratio is bounded however dark the light along the line, and the strength scales the exponent.
        assert_eq!(lateral_ratio([0.0; 3], [1.0; 3]), [1.0 / GRAD_RATIO_MAX; 3]);
        assert_eq!(
            lateral_ratio([0.0; 3], [0.0; 3]),
            [1.0; 3],
            "nothing at the crease point: no gradient"
        );
        let strong = crease_falloff([0.5; 3], 0.25, 1.0, 2.0)[0];
        assert!((strong - 0.5).abs() < 1e-5, "{strong}");
        // Per channel: a light edge of one hue lowers that channel alone.
        let tint = crease_falloff(lateral_ratio([1.0, 0.5, 1.0], [1.0; 3]), 0.5, 1.0, 1.0);
        assert!((tint[0] - 1.0).abs() < 1e-6 && tint[1] < 0.55, "{tint:?}");
    }

    #[test]
    fn the_shaders_hold_the_constants_this_model_mirrors() {
        let common = include_str!("../shaders/ddgi_common.wgsl");
        let blend = include_str!("../shaders/ddgi_blend.wgsl");
        for line in [
            "const DDGI_GRAD_STEP: f32 = 0.5;",
            "const DDGI_GRAD_CREASES: u32 = 24u;",
            "const DDGI_GRAD_WORDS: u32 = 12u;",
            "const DDGI_GRAD_RATIO_MAX: f32 = 4.0;",
            "const DDGI_CTRL_GRADIENTS: u32 = 67108864u;",
            "const DDGI_CREASE_CLEARANCE: f32 = 0.08;",
            "return exp2(log2(ratio) * min(abs(u) * k, 1.0));",
            "vec3<f32>(1.0 / DDGI_GRAD_RATIO_MAX),\n        vec3<f32>(1.0),",
            "let eps = vec3<f32>(0.02 * max(center.r, max(center.g, center.b)) + 1e-6);",
        ] {
            assert!(common.contains(line), "ddgi_common.wgsl lacks {line}");
        }
        for line in [
            "const DDGI_GRAD_HIT_GAIN_MAX: f32 = 64.0;",
            "const DDGI_SURFACE_GAIN_MAX: f32 = 8.0;",
            "let gain = (t * t / len2) * (facing / max(-dot(m, w_dir), 0.05));",
            "if (dot(wg_dirs[r] * ray.w - at, side) - DDGI_CREASE_CLEARANCE * s <= 0.03 * s) {",
            "} else if (dot(wg_dirs[r], side) <= 0.05) {",
            "let bits = bitcast<vec4<u32>>(mix(ddgi_finite_or4(fresh, old), old, h));",
        ] {
            assert!(blend.contains(line), "ddgi_blend.wgsl lacks {line}");
        }
        assert_eq!(crate::ddgi::RAYS_PER_PROBE, 64);
    }

    /// KIF-0717: when a probe's crease stops being estimated (`crease.w <= 0.0`) while its wall
    /// persists in `ddgi_surface_word`, `blend_crease_sums` must zero the stored gradient sums
    /// rather than decaying both numerator and denominator by hysteresis (which preserves the stale
    /// ratio and leaks stale direction into any subsequent estimate).
    #[test]
    fn kib_render_gi_probe_updates_vanished_crease_gradient_resets_sums() {
        let blend = include_str!("../shaders/ddgi_blend.wgsl");
        let start = blend
            .find("fn blend_crease_sums(")
            .expect("blend_crease_sums exists");
        let end = blend[start..]
            .find("\n@compute")
            .map(|o| start + o)
            .expect("blend_crease_sums ends before next entry point");
        let body = &blend[start..end];
        assert!(
            body.contains("if (crease.w <= 0.0)"),
            "blend_crease_sums must explicitly reset when crease estimation vanishes:\n{body}"
        );
        assert!(
            body.contains("ddgi_data[w] = 0u;"),
            "blend_crease_sums must zero stored gradient words on vanished/blocked crease:\n{body}"
        );

        // Mirror `blend_crease_sums` + `ddgi_crease_lateral` state machine:
        // active (+along bright, -along dark) -> vanished while wall persists -> zeroed -> neutral ->
        // new estimate with flipped direction (+along dark, -along bright) cannot inherit old direction.
        type CreaseEstimate = ([f32; 4], Option<[f32; 4]>, Option<[f32; 4]>);
        let step_sums = |old: [[f32; 4]; 3], fresh: Option<CreaseEstimate>, h: f32| -> [[f32; 4]; 3] {
            let Some((c, p, m)) = fresh else {
                return [[0.0; 4]; 3];
            };
            let mix4 = |a: [f32; 4], b: [f32; 4]| std::array::from_fn(|i| a[i] * (1.0 - h) + b[i] * h);
            [
                mix4(c, old[0]),
                p.map_or([0.0; 4], |v| mix4(v, old[1])),
                m.map_or([0.0; 4], |v| mix4(v, old[2])),
            ]
        };
        let lookup = |sums: [[f32; 4]; 3], u: f32| -> [f32; 3] {
            let c = sums[0];
            let l = if u < 0.0 { sums[2] } else { sums[1] };
            if c[3] <= 0.0 || l[3] <= 0.0 {
                return [1.0; 3];
            }
            let cm = [c[0] / c[3], c[1] / c[3], c[2] / c[3]];
            let lm = [l[0] / l[3], l[1] / l[3], l[2] / l[3]];
            crease_falloff(lateral_ratio(lm, cm), u, 1.0, 1.0)
        };
        let h = 0.97f32;
        let mut sums = [[0.0; 4]; 3];
        // Active crease: center=10, +along=10 (bright), -along=2 (dark).
        for _ in 0..40 {
            sums = step_sums(
                sums,
                Some((
                    [10.0, 10.0, 10.0, 1.0],
                    Some([10.0, 10.0, 10.0, 1.0]),
                    Some([2.0, 2.0, 2.0, 1.0]),
                )),
                h,
            );
        }
        assert!(lookup(sums, -GRAD_STEP)[0] < 0.3);
        assert!((lookup(sums, GRAD_STEP)[0] - 1.0).abs() < 1e-5);
        // Crease disappears while wall stays listed: sums reset to 0, lookup immediately neutral.
        sums = step_sums(sums, None, h);
        assert_eq!(sums, [[0.0; 4]; 3]);
        assert_eq!(lookup(sums, -GRAD_STEP), [1.0; 3]);
        assert_eq!(lookup(sums, GRAD_STEP), [1.0; 3]);
        // New crease estimate with flipped direction (+along=2 dark, -along=10 bright):
        // single update reflects ONLY new direction with zero stale inheritance.
        sums = step_sums(
            sums,
            Some((
                [10.0, 10.0, 10.0, 1.0],
                Some([2.0, 2.0, 2.0, 1.0]),
                Some([10.0, 10.0, 10.0, 1.0]),
            )),
            h,
        );
        assert!(
            lookup(sums, GRAD_STEP)[0] < 0.3,
            "new +along dark falloff immediate"
        );
        assert!(
            (lookup(sums, -GRAD_STEP)[0] - 1.0).abs() < 1e-5,
            "old -along dark falloff must not survive reset"
        );
    }
}
