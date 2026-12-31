// SPDX-License-Identifier: MPL-2.0
//! What a ground burst throws: how many large rocks, how big, from where, how fast and how hot.
//! Pure functions; every number feeds a simulated body, so the transcendental ones are the
//! `det_*` kernels and nothing reads a clock.
//!
//! With `W` the charge (kg of TNT), `D = 2R` the crater and `L` a rock's longest axis:
//!
//! - **Crater.** `D = 0.8 W^(1/3)` m, the soil crater of Kinney and Graham (1985) the crash effects
//!   use (`regia_vfx::crash::CrashScale::crater`).
//! - **Largest rock.** `L₁ = 0.25 D^0.7` m (Lee et al. 1996), the upper edge of Moore's (1971) band.
//! - **Sizes.** A cumulative count `N(>L) ∝ L^-3`, so the `i`-th largest rock is `L₁ i^(-1/3)`.
//! - **Launch speed.** The point-source ejecta law in gravity units (Housen, Schmidt and Holsapple
//!   1983; Housen and Holsapple 2011): `v = C √(gR) (x/R)^(-1/μ) (1 - x/(n R))^p` for material
//!   that leaves at `x` from the centre, dry-sand constants. The mass launched inside `x` grows as
//!   `x³`, which is how `x` is drawn.
//! - **Big rocks are slow.** The spall fragment size falls as `v^(-2/3)` (Melosh 1984), so a rock's
//!   top speed goes as `L^(-3/2)`: `√i` times the largest one's, which leaves near the rim.
//! - **Cooling.** A body losing heat by radiation alone: `T(t) = T₀ (1 + 3 k T₀³ t)^(-1/3)` with
//!   `k = 6 ε σ / (ρ c L f)`, `f` the hot share of the rock.
//!
//! `docs/provenance.md` has the sources and what was checked.

use regia_core::math::{Quat, Rng, Vec3, det_cbrt, det_powf, det_quat_from_axis_angle, det_sin_cos};

/// Density of the thrown rock (granite), kg/m³.
pub const ROCK_DENSITY: f32 = 2_700.0;
/// Drag coefficient of a tumbling angular rock (a sphere is about 0.47, a cube 1.05).
pub const ROCK_CD: f32 = 1.0;
/// Mean frontal area of a tumbling rock over `L²`: the mean of the three projections of an
/// ellipsoid with [`AXES`].
pub const ROCK_AREA: f32 = 0.41;
/// Mean axis ratios of impact fragments, `2 : √2 : 1` (Fujiwara et al. 1978). The short axis is
/// the local Y, so a rock lies flat.
pub const AXES: Vec3 = Vec3::new(1.0, 0.5, std::f32::consts::FRAC_1_SQRT_2);
/// How many rock shapes there are.
pub const SHAPES: u8 = 6;
/// Below this temperature a body is dark to the eye (the Draper point), kelvin.
pub const DARK_K: f32 = 798.0;

/// Velocity exponent of dry sand.
const MU: f32 = 0.41;
/// `C` of the speed law, from the paper's sand constants `C₁ = 0.55` and `H₁ = 0.59`:
/// `C₁ κ^(-1/μ - 1/2)` with `κ = (4π/3)^(1/3) H₁`.
const SPEED_C: f32 = 0.638;
/// Outer edge of the excavated ground, in crater radii.
const EDGE_N: f32 = 1.3;
/// Exponent of the edge cut-off.
const EDGE_P: f32 = 0.3;
/// Rocks leave from this share of the crater radius outward: closer in the ground is crushed.
const INNER: f32 = 0.3;
/// Where the largest rock leaves, in crater radii: next to the rim, as field craters show.
const LARGEST_FROM: f32 = 0.8;
/// Launch elevation, degrees above the ground (excavation flow: 45 with a spread of about 10).
const ELEVATION_DEG: [f32; 2] = [35.0, 55.0];
/// Most a rock spins at launch, as a share of the rate that would roll it at its own speed.
const SPIN_SHARE: f32 = 0.3;

/// Emissivity of rock.
const EMISSIVITY: f64 = 0.9;
/// Stefan–Boltzmann constant, W/(m² K⁴).
const SIGMA: f64 = 5.670_374e-8;
/// Specific heat of hot basalt, J/(kg K).
const SPECIFIC_HEAT: f64 = 1_000.0;

/// Radius of the crater of `tnt_kg` going off on soil, metres.
#[must_use]
pub fn crater_radius(tnt_kg: f32) -> f32 {
    if tnt_kg.is_finite() {
        0.4 * det_cbrt(tnt_kg)
    } else {
        0.0
    }
}

/// Longest axis of the largest rock a crater of radius `crater_m` throws, metres.
#[must_use]
pub fn largest_rock(crater_m: f32) -> f32 {
    0.25 * det_powf(2.0 * crater_m.max(0.0), 0.7)
}

/// Launch speed (m/s) of ground that leaves at `x` crater radii from the centre under gravity `g`.
#[must_use]
pub fn launch_speed(x: f32, crater_m: f32, g: f32) -> f32 {
    let x = x.clamp(INNER, 1.0);
    SPEED_C * (g * crater_m).max(0.0).sqrt() * det_powf(x, -1.0 / MU) * det_powf(1.0 - x / EDGE_N, EDGE_P)
}

/// Surface temperature (kelvin) `age_s` seconds after a rock of longest axis `size_m` left at
/// `start_k`. `hot_share` (0 to 1) is how much of the rock is hot: 1 is hot right through.
#[must_use]
pub fn temperature(start_k: f32, size_m: f32, hot_share: f32, age_s: f32) -> f32 {
    let depth = f64::from(size_m) * f64::from(hot_share);
    if !(depth.is_finite() && depth > 0.0 && start_k.is_finite() && start_k > 0.0) {
        return 0.0;
    }
    let t0 = f64::from(start_k);
    let k = 6.0 * EMISSIVITY * SIGMA / (f64::from(ROCK_DENSITY) * SPECIFIC_HEAT * depth);
    let spent = 1.0 + 3.0 * k * t0 * t0 * t0 * f64::from(age_s.max(0.0));
    start_k / det_cbrt(spent as f32)
}

/// How long such a rock is visible in the dark, seconds.
#[must_use]
pub fn glow_seconds(start_k: f32, size_m: f32, hot_share: f32) -> f32 {
    // The temperature law solved for `DARK_K`, with the rate read back from its first second.
    if start_k <= DARK_K || temperature(start_k, size_m, hot_share, 0.0) <= 0.0 {
        return 0.0;
    }
    let cube = |v: f32| v * v * v;
    let t0 = f64::from(start_k);
    let depth = f64::from(size_m) * f64::from(hot_share);
    let k = 6.0 * EMISSIVITY * SIGMA / (f64::from(ROCK_DENSITY) * SPECIFIC_HEAT * depth);
    ((f64::from(cube(start_k / DARK_K)) - 1.0) / (3.0 * k * t0 * t0 * t0)) as f32
}

/// One rock as it leaves the ground.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RockLaunch {
    /// Longest axis, metres.
    pub size_m: f32,
    /// Which of the [`SHAPES`] it has.
    pub shape: u8,
    /// Offset from the burst's point on the ground: X and Z on the ground, Y the lift that keeps
    /// it clear of the rocks launched beside it.
    pub offset: Vec3,
    /// Launch velocity, m/s.
    pub velocity: Vec3,
    /// Spin, rad/s.
    pub spin: Vec3,
    /// Orientation.
    pub rotation: Quat,
}

/// The rocks of a ground burst, largest first: at most `count`, none shorter than `min_size_m`.
///
/// The draws of rock `i` depend only on `seed` and `i`, so a smaller `count` keeps the rocks that
/// remain. Empty without a charge or without gravity.
#[must_use]
pub fn plan(seed: u64, tnt_kg: f32, g: f32, count: u32, min_size_m: f32) -> Vec<RockLaunch> {
    let crater = crater_radius(tnt_kg);
    let largest = largest_rock(crater);
    if !(crater > 0.0 && g.is_finite() && g > 0.0) {
        return Vec::new();
    }
    let slowest = launch_speed(LARGEST_FROM, crater, g);
    let mut out: Vec<RockLaunch> = Vec::new();
    for i in 1..=count {
        let size_m = largest / det_cbrt(i as f32);
        if size_m < min_size_m {
            break;
        }
        let mut rng = Rng::with_stream(seed, u64::from(i).wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let inner = INNER * INNER * INNER;
        let x = if i == 1 {
            LARGEST_FROM
        } else {
            det_cbrt(inner + (1.0 - inner) * rng.f32())
        };
        let speed = launch_speed(x, crater, g).min(slowest * (i as f32).sqrt());
        let (sin_az, cos_az) = det_sin_cos(std::f32::consts::TAU * rng.f32());
        let elevation = ELEVATION_DEG[0] + (ELEVATION_DEG[1] - ELEVATION_DEG[0]) * rng.f32();
        let (sin_el, cos_el) = det_sin_cos(elevation.to_radians());
        let out_dir = Vec3::new(cos_az, 0.0, sin_az);
        // It rolls outward as it leaves, about the level axis across its path, with some wobble.
        let across = Vec3::new(sin_az, 0.0, -cos_az);
        let wobble = Vec3::new(rng.f32() - 0.5, rng.f32() - 0.5, rng.f32() - 0.5);
        let spin = (across + wobble) * (SPIN_SHARE * rng.f32() * 2.0 * speed / size_m);
        let rotation = det_quat_from_axis_angle(
            (wobble + Vec3::Y * 2.0).normalize(),
            std::f32::consts::TAU * rng.f32(),
        );
        let mut offset = out_dir * (x * crater);
        // Bounding spheres of rocks launched together never touch: stack where they would.
        offset.y = 0.5 * size_m;
        for other in &out {
            let reach = 0.5 * (size_m + other.size_m);
            let flat = Vec3::new(offset.x - other.offset.x, 0.0, offset.z - other.offset.z);
            if flat.length_squared() < reach * reach {
                offset.y = offset.y.max(other.offset.y + reach);
            }
        }
        out.push(RockLaunch {
            size_m,
            shape: (rng.next_u32() % u32::from(SHAPES)) as u8,
            offset,
            velocity: (out_dir * cos_el + Vec3::Y * sin_el) * speed,
            spin,
            rotation,
        });
    }
    out
}

/// The corners of rock shape `shape` for a longest axis of 1 m: an icosahedron pushed in at random
/// and squashed to [`AXES`], centred on its bounds.
#[must_use]
pub fn shape_corners(shape: u8) -> [Vec3; 12] {
    const PHI: f32 = std::f32::consts::GOLDEN_RATIO;
    let mut rng = Rng::with_stream(0x726f_636b, u64::from(shape));
    let mut corners = [Vec3::ZERO; 12];
    for (i, corner) in corners.iter_mut().enumerate() {
        let a = if i & 1 == 0 { 1.0 } else { -1.0 };
        let b = if i & 2 == 0 { PHI } else { -PHI };
        let p = match i / 4 {
            0 => Vec3::new(b, 0.0, a),
            1 => Vec3::new(a, b, 0.0),
            _ => Vec3::new(0.0, a, b),
        };
        *corner = p.normalize() * AXES * (0.8 + 0.2 * rng.f32());
    }
    let lo = corners.iter().fold(Vec3::INFINITY, |m, c| m.min(*c));
    let hi = corners.iter().fold(Vec3::NEG_INFINITY, |m, c| m.max(*c));
    let mid = (lo + hi) * 0.5;
    let longest = (hi - lo).max_element();
    corners.map(|c| (c - mid) / longest)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KG: f32 = 8_000.0;
    const G: f32 = 9.81;

    #[test]
    fn eight_tonnes_throw_what_the_published_fits_say() {
        // D = 0.8 * 20 = 16 m; L1 = 0.25 * 16^0.7 = 1.741 m.
        assert!((crater_radius(KG) - 8.0).abs() < 1e-4);
        assert!((largest_rock(8.0) - 1.741).abs() < 1e-3, "{}", largest_rock(8.0));
        let rocks = plan(7, KG, G, 1_000, 0.3);
        // N(>0.3) = (1.741/0.3)^3 = 195.
        assert_eq!(rocks.len(), 195);
        for size in [0.4f32, 0.6, 0.9] {
            let n = rocks.iter().filter(|r| r.size_m >= size).count() as f32;
            let want = (1.741 / size).powi(3);
            assert!((n - want).abs() <= 1.0, "N(>{size}) {n} vs {want}");
        }
    }

    #[test]
    fn the_speed_constant_is_the_one_derived_from_the_paper() {
        let kappa = (4.0 * std::f64::consts::PI / 3.0).cbrt() * 0.59;
        let c = 0.55 * kappa.powf(-1.0 / 0.41 - 0.5);
        assert!((c - f64::from(SPEED_C)).abs() < 1e-3, "{c}");
    }

    #[test]
    fn speeds_fall_outward_and_big_rocks_are_slow() {
        let mut last = f32::INFINITY;
        for i in 3..=10u8 {
            let v = launch_speed(f32::from(i) * 0.1, 8.0, G);
            assert!(v < last && v > 0.0);
            last = v;
        }
        let rocks = plan(7, KG, G, 1_000, 0.3);
        let slowest = launch_speed(LARGEST_FROM, 8.0, G);
        for (i, r) in rocks.iter().enumerate() {
            let cap = slowest * ((i + 1) as f32).sqrt();
            assert!(r.velocity.length() <= cap * 1.000_1, "rock {i}");
            assert!(r.velocity.y > 0.0 && r.velocity.is_finite() && r.spin.is_finite());
        }
        assert!(rocks.iter().any(|r| r.velocity.length() > 5.0 * slowest));
    }

    #[test]
    fn a_smaller_budget_keeps_the_same_rocks_and_a_seed_changes_them() {
        let all = plan(7, KG, G, 60, 0.3);
        assert_eq!(plan(7, KG, G, 10, 0.3), all[..10]);
        assert_ne!(plan(8, KG, G, 60, 0.3), all);
        assert!(
            plan(7, 0.2, G, 60, 0.3).is_empty(),
            "a grenade throws no large rock"
        );
        for (kg, g) in [(0.0, G), (f32::NAN, G), (KG, 0.0), (KG, f32::NAN)] {
            assert!(plan(7, kg, g, 60, 0.3).is_empty());
        }
    }

    #[test]
    fn rocks_never_start_inside_each_other() {
        for seed in 0..20 {
            let rocks = plan(seed, KG, G, 200, 0.3);
            for (i, a) in rocks.iter().enumerate() {
                for b in &rocks[..i] {
                    let reach = 0.5 * (a.size_m + b.size_m);
                    assert!(a.offset.distance(b.offset) >= reach * 0.999, "seed {seed}");
                }
            }
        }
    }

    #[test]
    fn a_rock_cools_slower_the_bigger_it_is() {
        let mut last = 0.0;
        for size in [0.3, 0.6, 1.2, 2.4] {
            let seconds = glow_seconds(1_400.0, size, 0.05);
            assert!(
                (seconds / last - 2.0).abs() < 0.01 || last == 0.0,
                "linear in size"
            );
            let at = temperature(1_400.0, size, 0.05, seconds);
            assert!((at - DARK_K).abs() < 0.5, "{size} m: {at} K");
            last = seconds;
        }
        assert_eq!(temperature(1_400.0, 1.0, 0.05, 0.0), 1_400.0);
        assert_eq!(glow_seconds(700.0, 1.0, 1.0), 0.0);
        assert_eq!(temperature(1_400.0, 0.0, 1.0, 1.0), 0.0);
        // Hot right through, 1 m of basalt needs over an hour.
        assert!((4_000.0..6_000.0).contains(&glow_seconds(1_400.0, 1.0, 1.0)));
    }

    #[test]
    fn shapes_are_flat_rocks_one_metre_long() {
        for shape in 0..SHAPES {
            let c = shape_corners(shape);
            let lo = c.iter().fold(Vec3::INFINITY, |m, p| m.min(*p));
            let hi = c.iter().fold(Vec3::NEG_INFINITY, |m, p| m.max(*p));
            let size = hi - lo;
            assert!((size.max_element() - 1.0).abs() < 1e-5);
            assert!(size.y < size.x && size.y < size.z, "{size}");
        }
    }

    /// The launches feed a simulation, so their bits are pinned for every target.
    #[test]
    fn the_bits_are_pinned() {
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        let mut eat = |v: f32| hash = (hash ^ u64::from(v.to_bits())).wrapping_mul(0x0000_0100_0000_01b3);
        for r in plan(7, KG, G, 64, 0.3) {
            for v in [r.offset, r.velocity, r.spin] {
                v.to_array().into_iter().for_each(&mut eat);
            }
            r.rotation.to_array().into_iter().for_each(&mut eat);
            eat(r.size_m);
        }
        for shape in 0..SHAPES {
            for c in shape_corners(shape) {
                c.to_array().into_iter().for_each(&mut eat);
            }
        }
        eat(temperature(1_400.0, 0.8, 0.05, 30.0));
        assert_eq!(hash, 0x09d8_14e5_b122_b2a8, "{hash:#018x}");
    }
}
