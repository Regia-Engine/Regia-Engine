// SPDX-License-Identifier: MPL-2.0
//! The blast front's one clock (ADR-1497, ADR-17526): where the front of an explosion is, when it
//! reaches a point, and how fast it runs there.
//!
//! A strong shock outruns sound and slows to it as it spreads. The clock follows from the peak
//! overpressure alone:
//!
//! - The side-on overpressure ratio `p/P₀` at the scaled distance `z = r / W^(1/3)` (m/kg^(1/3))
//!   is the Kinney–Graham fit (Kinney and Graham, *Explosive Shocks in Air*, 2nd ed., 1985), the
//!   one the engine's blast wind and airblast use.
//! - The Rankine–Hugoniot relations give the front's Mach number from it:
//!   `M = √(1 + (γ+1)/(2γ) · p/P₀)`, `γ = 1.4`.
//! - The arrival time is the integral of `dr / (c₀ M(r))` from the centre, `c₀` =
//!   [`SPEED_OF_SOUND_M_S`]. The fit is finite at the centre (`M ≈ 26`), so the integral needs no
//!   starting radius and [`BlastFront::radius`] starts at 0 when the charge goes off.
//!
//! In scaled units the integral `τ(z) = ∫₀ᶻ dζ / M(ζ)` is one curve for every charge. It is
//! tabulated once (eight knots per octave) and read through cubic Hermite segments whose end
//! slopes are the exact `1/M`, so it is smooth and strictly increasing;
//! [`BlastFront::radius`] inverts the very same segments, so the two are inverses to
//! [`ROUND_TRIP_RELATIVE_ERROR`]. Everything is `f64` with `+ − × ÷ √` and integer operations
//! only: the same bits on every target, so simulation may read it.

use std::sync::LazyLock;

use crate::SPEED_OF_SOUND_M_S;
use crate::math::det_cbrt;

/// Ratio of specific heats of air.
const GAMMA: f64 = 1.4;
/// How many times larger a free-air charge a surface burst acts as: the ground reflects the
/// hemisphere of the blast that would have gone down (2 for a rigid surface, about 1.8 on soil
/// and snow, which absorb some of it).
pub const SURFACE_BURST_FACTOR: f32 = 1.8;
/// Bound on `|radius(arrival(r)) − r| / r` and on the reverse, in `f64`.
pub const ROUND_TRIP_RELATIVE_ERROR: f64 = 1.0e-12;
/// Clock slack when testing whether the front has reached a point, seconds: it absorbs the
/// rounding of a fixed step summed in `f64` (a 60 Hz step stored as `f32` is 5e-8 relative off).
pub const ARRIVAL_SLACK_S: f64 = 1.0e-6;

/// Exponent of the first knot: `z = 2^-6`.
const FIRST_OCTAVE: i64 = -6;
/// Octaves tabulated: the last knot is `z = 2^14` (the front is within 2e-5 of `c₀` there).
const OCTAVES: usize = 20;
/// Knots per octave (a power of two: a knot index is the top bits of the `f64`).
const KNOTS: usize = 8;
const KNOT_BITS: u32 = KNOTS.trailing_zeros();
const SEGMENTS: usize = OCTAVES * KNOTS;

/// Kinney–Graham peak side-on overpressure ratio `p/P₀` at scaled distance `z`, m/kg^(1/3).
#[must_use]
pub fn overpressure_ratio(z: f64) -> f64 {
    let sq = |v: f64| v * v;
    808.0 * (1.0 + sq(z / 4.5)) / ((1.0 + sq(z / 0.048)) * (1.0 + sq(z / 0.32)) * (1.0 + sq(z / 1.35))).sqrt()
}

/// Mach number of a shock front of peak overpressure ratio `p/P₀` (Rankine–Hugoniot).
#[must_use]
pub fn front_mach(ratio: f64) -> f64 {
    (1.0 + (GAMMA + 1.0) / (2.0 * GAMMA) * ratio.max(0.0)).sqrt()
}

/// `1/M` at scaled distance `z`: the slope of `τ`.
fn slowness(z: f64) -> f64 {
    1.0 / front_mach(overpressure_ratio(z))
}

/// The knot at `index` (0..=[`SEGMENTS`]).
fn knot(index: usize) -> f64 {
    let octave = FIRST_OCTAVE + (index / KNOTS) as i64;
    let power = f64::from_bits(((octave + 1023) as u64) << 52);
    power * (1.0 + (index % KNOTS) as f64 / KNOTS as f64)
}

/// `(z, τ, 1/M)` at every knot.
struct Table([(f64, f64, f64); SEGMENTS + 1]);

static TABLE: LazyLock<Table> = LazyLock::new(|| {
    // Five-point Gauss–Legendre on [a, b].
    let integrate = |a: f64, b: f64| {
        const NODES: [(f64, f64); 5] = [
            (0.0, 0.568_888_888_888_888_9),
            (-0.538_469_310_105_683_1, 0.478_628_670_499_366_47),
            (0.538_469_310_105_683_1, 0.478_628_670_499_366_47),
            (-0.906_179_845_938_664, 0.236_926_885_056_189_08),
            (0.906_179_845_938_664, 0.236_926_885_056_189_08),
        ];
        let (mid, half) = (0.5 * (a + b), 0.5 * (b - a));
        let mut sum = 0.0;
        for (x, w) in NODES {
            sum += w * slowness(mid + half * x);
        }
        sum * half
    };
    let mut knots = [(0.0, 0.0, 0.0); SEGMENTS + 1];
    let mut last = 0.0;
    let mut tau = 0.0;
    for (i, k) in knots.iter_mut().enumerate() {
        let z = knot(i);
        tau += integrate(last, z);
        *k = (z, tau, slowness(z));
        last = z;
    }
    Table(knots)
});

/// Cubic Hermite value and slope at `u` (0..=1) of the segment from `a` to `b`.
fn hermite(a: (f64, f64, f64), b: (f64, f64, f64), u: f64) -> (f64, f64) {
    let h = b.0 - a.0;
    let (da, db, rise) = (a.2 * h, b.2 * h, b.1 - a.1);
    // rise and slopes to power-basis coefficients.
    let c2 = 3.0 * rise - 2.0 * da - db;
    let c3 = da + db - 2.0 * rise;
    let value = a.1 + u * (da + u * (c2 + u * c3));
    let slope = da + u * (2.0 * c2 + u * 3.0 * c3);
    (value, slope)
}

/// `τ(z) = ∫₀ᶻ dζ/M(ζ)` for `z ≥ 0`.
fn tau_of(z: f64) -> f64 {
    let k = &TABLE.0;
    let (first, last) = (k[0], k[SEGMENTS]);
    if z <= first.0 {
        return z * (first.1 / first.0);
    }
    if z >= last.0 {
        return last.1 + (z - last.0) * last.2;
    }
    let base = ((FIRST_OCTAVE + 1023) as u64) << KNOT_BITS;
    let i = ((z.to_bits() >> (52 - KNOT_BITS)) - base) as usize;
    let (a, b) = (k[i], k[i + 1]);
    hermite(a, b, (z - a.0) / (b.0 - a.0)).0
}

/// The inverse of [`tau_of`], for `tau ≥ 0`.
fn z_of(tau: f64) -> f64 {
    let k = &TABLE.0;
    let (first, last) = (k[0], k[SEGMENTS]);
    if tau <= first.1 {
        return tau * (first.0 / first.1);
    }
    if tau >= last.1 {
        return last.0 + (tau - last.1) / last.2;
    }
    let i = k.partition_point(|n| n.1 <= tau) - 1;
    let (a, b) = (k[i], k[i + 1]);
    // Newton from the chord. The segment is near linear, so it converges quadratically from
    // there; a fixed count keeps the work (and the bits) independent of the input.
    let mut u = (tau - a.1) / (b.1 - a.1);
    for _ in 0..5 {
        let (value, slope) = hermite(a, b, u);
        u = (u - (value - tau) / slope).clamp(0.0, 1.0);
    }
    a.0 + u * (b.0 - a.0)
}

/// The front of one blast. Build it once per blast and frame, then ask it as often as needed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BlastFront {
    cbrt_kg: f64,
}

impl BlastFront {
    /// The front of `charge_kg` of TNT going off in free air (multiply a charge on the ground by
    /// [`SURFACE_BURST_FACTOR`], or use [`Self::surface_burst`]). A non-positive or non-finite
    /// charge is an infinitely weak one: its front runs at the speed of sound from the start.
    #[must_use]
    pub fn new(charge_kg: f32) -> Self {
        let cbrt = if charge_kg.is_finite() && charge_kg > 0.0 {
            f64::from(det_cbrt(charge_kg))
        } else {
            0.0
        };
        Self { cbrt_kg: cbrt }
    }

    /// The front of `charge_kg` of TNT going off on the ground.
    #[must_use]
    pub fn surface_burst(charge_kg: f32) -> Self {
        Self::new(charge_kg * SURFACE_BURST_FACTOR)
    }

    /// The charge whose peak side-on overpressure at `distance_m` is `overpressure_ratio · P₀`
    /// (the inverse of [`overpressure_ratio`], by bisection): the clock of a blast known only by
    /// its pressure at one place. A bad input gives the speed-of-sound front.
    #[must_use]
    pub fn from_overpressure(ratio: f64, distance_m: f32) -> Self {
        let distance = f64::from(distance_m);
        if !(ratio.is_finite() && ratio > 0.0 && distance.is_finite() && distance > 0.0) {
            return Self { cbrt_kg: 0.0 };
        }
        // The ratio falls strictly with z.
        let (mut near, mut far) = (knot(0), knot(SEGMENTS));
        for _ in 0..80 {
            let mid = 0.5 * (near + far);
            if overpressure_ratio(mid) > ratio {
                near = mid;
            } else {
                far = mid;
            }
        }
        Self {
            cbrt_kg: distance / (0.5 * (near + far)),
        }
    }

    /// Seconds the front takes to reach `distance_m` (0 for a non-positive or NaN distance).
    #[must_use]
    pub fn arrival_seconds(&self, distance_m: f64) -> f64 {
        if distance_m.is_nan() || distance_m <= 0.0 {
            return 0.0;
        }
        let c0 = f64::from(SPEED_OF_SOUND_M_S);
        if self.cbrt_kg <= 0.0 {
            return distance_m / c0;
        }
        tau_of(distance_m / self.cbrt_kg) * self.cbrt_kg / c0
    }

    /// Radius of the front `elapsed_s` seconds after the detonation, metres (0 before it or for
    /// a non-finite time): the inverse of [`Self::arrival_seconds`].
    #[must_use]
    pub fn radius(&self, elapsed_s: f64) -> f64 {
        if !elapsed_s.is_finite() || elapsed_s <= 0.0 {
            return 0.0;
        }
        let run = elapsed_s * f64::from(SPEED_OF_SOUND_M_S);
        if self.cbrt_kg <= 0.0 {
            return run;
        }
        z_of(run / self.cbrt_kg) * self.cbrt_kg
    }

    /// Speed of the front as it passes `distance_m`, m/s (`c₀ M`; never below `c₀`).
    #[must_use]
    pub fn speed_at(&self, distance_m: f64) -> f64 {
        let c0 = f64::from(SPEED_OF_SOUND_M_S);
        if self.cbrt_kg <= 0.0 || !distance_m.is_finite() {
            return c0;
        }
        c0 * front_mach(overpressure_ratio(distance_m.max(0.0) / self.cbrt_kg))
    }

    /// Whether a front `elapsed_s` seconds old has reached `distance_m`, within
    /// [`ARRIVAL_SLACK_S`].
    #[must_use]
    pub fn reached(&self, elapsed_s: f64, distance_m: f64) -> bool {
        elapsed_s.is_finite() && elapsed_s + ARRIVAL_SLACK_S >= self.arrival_seconds(distance_m)
    }

    /// The fixed step (counted from the detonation's) on which the front reaches `distance_m` at
    /// `fixed_hz`, rounded up so it never arrives early. 0 for a non-positive or non-finite rate.
    #[must_use]
    pub fn arrival_step(&self, distance_m: f64, fixed_hz: f32) -> u64 {
        if !(fixed_hz.is_finite() && fixed_hz > 0.0) {
            return 0;
        }
        let steps = self.arrival_seconds(distance_m) * f64::from(fixed_hz);
        (steps - 1.0e-9).ceil().max(0.0) as u64
    }
}

/// The travel time every front reader shares: a positive finite `speed_m_s` is a constant-speed
/// front, anything else follows the [`BlastFront`] of `charge_kg` (the speed of sound without a
/// charge). Seconds; 0 for a non-positive or NaN distance.
#[must_use]
pub fn travel_seconds(speed_m_s: f32, charge_kg: f32, distance_m: f32) -> f64 {
    if distance_m.is_nan() || distance_m <= 0.0 {
        return 0.0;
    }
    if is_constant_speed(speed_m_s) {
        return f64::from(distance_m) / f64::from(speed_m_s);
    }
    BlastFront::new(charge_kg).arrival_seconds(f64::from(distance_m))
}

/// Whether a reader's speed setting names a constant speed (positive and finite) and not the
/// decaying front.
#[must_use]
pub fn is_constant_speed(speed_m_s: f32) -> bool {
    speed_m_s.is_finite() && speed_m_s > 0.0
}

#[cfg(test)]
mod tests {
    use super::*;

    const C0: f64 = SPEED_OF_SOUND_M_S as f64;

    /// A fine midpoint rule in `√z`, independent of the table.
    fn reference_tau(z: f64) -> f64 {
        let n = 200_000;
        let top = z.sqrt();
        (0..n)
            .map(|i| {
                let u = (f64::from(i) + 0.5) * top / f64::from(n);
                2.0 * u * slowness(u * u)
            })
            .sum::<f64>()
            * top
            / f64::from(n)
    }

    #[test]
    fn the_table_is_the_integral() {
        for z in [0.02, 0.1, 0.33, 1.0, 1.81, 5.3, 43.2, 333.0, 5_000.0] {
            let (got, want) = (tau_of(z), reference_tau(z));
            assert!((got / want - 1.0).abs() < 2.0e-5, "z {z}: {got} vs {want}");
        }
    }

    #[test]
    fn arrival_and_radius_are_inverses_and_increase() {
        for kg in [0.001f32, 1.0, 90.0, 1_800.0, 450_000.0, 1.8e6] {
            let front = BlastFront::new(kg);
            let (mut last_t, mut last_r) = (0.0, 0.0);
            let mut r = 0.001f64;
            while r < 1.0e5 {
                let t = front.arrival_seconds(r);
                assert!(t > last_t, "{kg} kg, {r} m: {t} after {last_t}");
                let back = front.radius(t);
                assert!(
                    (back / r - 1.0).abs() <= ROUND_TRIP_RELATIVE_ERROR,
                    "{kg} kg, {r} m: {back}"
                );
                assert!(back > last_r);
                let again = front.arrival_seconds(back);
                assert!((again / t - 1.0).abs() <= ROUND_TRIP_RELATIVE_ERROR);
                (last_t, last_r) = (t, back);
                r *= 1.013;
            }
        }
    }

    #[test]
    fn the_front_starts_fast_and_tends_to_sound() {
        let front = BlastFront::surface_burst(250_000.0);
        let mut last = f64::INFINITY;
        for d in [10.0, 50.0, 110.0, 139.0, 500.0, 1_000.0, 3_308.9, 20_000.0, 1.0e6] {
            let speed = front.speed_at(d);
            assert!(speed < last && speed >= C0, "{d} m: {speed}");
            // The reported speed is the clock's own.
            let h = 1.0e-3 * d;
            let run = 2.0 * h / (front.arrival_seconds(d + h) - front.arrival_seconds(d - h));
            assert!((run / speed - 1.0).abs() < 2.0e-3, "{d} m: {run} vs {speed}");
            last = speed;
        }
        assert!(front.speed_at(139.0) > 1.7 * C0);
        assert!(front.speed_at(3_308.9) < 1.01 * C0);
        assert!(front.speed_at(1.0e6) / C0 - 1.0 < 1.0e-4);
    }

    /// Published arrival times: the Kingery–Bulmash fit for a TNT hemisphere on the ground
    /// (Kingery and Bulmash, ARBRL-TR-02555, 1984, in the simplified polynomials of Swisdak 1994),
    /// `ln t = Σ aᵢ (ln Z)ⁱ`, ms/kg^(1/3). `docs/provenance.md` states how far the coefficients
    /// were checked. Its sound speed is 340.3 m/s, so times are compared on that one. The
    /// surface factor 1.8 is the only link between the two, and nothing here is fitted to the data.
    #[test]
    fn arrival_times_match_the_published_surface_burst_fit() {
        let published = |z: f64| {
            let near = [-0.7604, 1.8058, 0.1257, -0.0437, -0.0310, -0.00669];
            let far = [-0.7137, 1.5732, 0.5561, -0.4213, 0.1054, -0.00929];
            let l = z.ln();
            let fit = if z < 1.5 { near } else { far };
            fit.iter().rev().fold(0.0, |sum, a| sum * l + a).exp()
        };
        let front = BlastFront::surface_burst(1.0);
        for (z, bound) in [
            (0.5, 0.11),
            (1.0, 0.09),
            (2.0, 0.07),
            (5.0, 0.03),
            (10.0, 0.01),
            (20.0, 0.002),
            (40.0, 0.002),
        ] {
            let ours = front.arrival_seconds(z) * 1.0e3 * C0 / 340.3;
            let error = ours / published(z) - 1.0;
            assert!(error.abs() < bound, "Z {z}: {ours} vs {} ms", published(z));
            // A constant-speed front is far outside the bound everywhere.
            assert!(z / C0 * 1.0e3 / published(z) - 1.0 > 5.0 * bound);
        }
    }

    /// The size the owner judges (ADR-17526): at 3308.9 m from 250 t the front arrives 0.630 s
    /// before a sound-speed one (9.017 s, not 9.647 s).
    #[test]
    fn the_lead_at_the_showcase_camera() {
        let front = BlastFront::surface_burst(250_000.0);
        let arrival = front.arrival_seconds(3_308.9);
        assert!((arrival - 9.017).abs() < 1.0e-3, "{arrival}");
        assert!((3_308.9 / C0 - arrival - 0.630).abs() < 1.0e-3);
    }

    /// Simulation reads the clock, so its bits are pinned for every target.
    #[test]
    fn the_bits_are_pinned() {
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        for kg in [1.0f32, 1_800.0, 450_000.0] {
            let front = BlastFront::new(kg);
            for i in 1..200 {
                let d = f64::from(i * i) * 0.37;
                for v in [
                    front.arrival_seconds(d),
                    front.radius(d * 0.002),
                    front.speed_at(d),
                ] {
                    hash = (hash ^ v.to_bits()).wrapping_mul(0x0000_0100_0000_01b3);
                }
            }
        }
        assert_eq!(hash, 0x71bf_7715_f1b7_5e74, "{hash:#018x}");
    }

    #[test]
    fn no_charge_is_a_sound_wave_and_bad_input_is_harmless() {
        for kg in [0.0, -1.0, f32::NAN, f32::INFINITY] {
            let front = BlastFront::new(kg);
            assert_eq!(front.arrival_seconds(686.0), 2.0);
            assert_eq!(front.radius(2.0), 686.0);
            assert_eq!(front.speed_at(1.0), C0);
        }
        let front = BlastFront::new(10.0);
        assert_eq!(front.arrival_seconds(f64::NAN), 0.0);
        assert_eq!(front.arrival_seconds(-3.0), 0.0);
        assert_eq!(front.radius(f64::NAN), 0.0);
        assert_eq!(front.radius(-1.0), 0.0);
        assert!(!front.reached(f64::NAN, 0.0));
        assert_eq!(front.arrival_step(100.0, 0.0), 0);
    }

    #[test]
    fn a_constant_speed_keeps_the_division() {
        assert_eq!(
            travel_seconds(343.0, 1.0e6, 3_308.9),
            f64::from(3_308.9f32) / 343.0
        );
        assert_eq!(travel_seconds(0.0, 0.0, 686.0), 2.0);
        assert!(travel_seconds(0.0, 1.0e6, 686.0) < 2.0);
        assert_eq!(travel_seconds(343.0, 0.0, f32::NAN), 0.0);
    }

    #[test]
    fn a_pressure_at_a_distance_names_the_same_front() {
        for kg in [5.0f32, 1_800.0, 450_000.0] {
            let front = BlastFront::new(kg);
            let distance = 5.0 * det_cbrt(kg);
            let ratio = overpressure_ratio(f64::from(distance) / f64::from(det_cbrt(kg))) as f32;
            let back = BlastFront::from_overpressure(f64::from(ratio), distance);
            for d in [10.0, 500.0, 3_000.0] {
                let gap = front.arrival_seconds(d) - back.arrival_seconds(d);
                assert!(gap.abs() < 1.0e-6, "{kg} kg, {d} m: {gap}");
            }
        }
    }
}
