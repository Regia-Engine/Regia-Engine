// SPDX-License-Identifier: MPL-2.0
//! Blades in the wind field (spec 141 § 7.1, ADR-11174): the closed-form response of a
//! single-mode blade to the travelling gust fronts of the scene's `WindField` (spec 141 § 5.4), so
//! a front visibly runs across a meadow, and the blades' lift and lean on the shared world
//! displacement field (§ 5.7).
//!
//! A front reaches a blade at `t_a = t_spawn + along / c` (`along` the blade's distance past the
//! spawn line, `c` the front speed). Its wind is modelled as a step up of the front's strength
//! (times the Gaussian across the front) at the centroid of the rise and a step down one decay
//! length later; the blade's response to each step is the second-order step response
//! `1 − e^(−ζωτ)(cos ω_d τ + ζω/ω_d sin ω_d τ)` (spec 141 § 4.5). Every blade of a meadow therefore
//! peaks the same time after its own arrival, and the peaks travel at the front's speed.
//!
//! `grass.wgsl` evaluates the same function from [`gust_words`]; this is its CPU mirror.

use regia_render::foliage_dynamics::runtime::GroundMotion;
use regia_scene::wind_field::GustFront;

/// Fronts the grass shader reads at most (the field keeps at most 8 per region, spec 141 § 5.4).
pub const GRASS_MAX_FRONTS: usize = 8;

/// Damping ratio of a blade's single mode.
pub const BLADE_ZETA: f32 = 0.3;

/// Bend per m/s of response, radians.
pub const BLADE_GUST_RAD_PER_M_S: f32 = 0.06;

/// Largest gust bend, radians.
pub const BLADE_GUST_MAX_RAD: f32 = 1.0;

/// A blade's first-mode frequency (spec 141 § 7.1: 2-5 Hz by grass class): 5 Hz for a lawn
/// blade (≤ 0.15 m), falling with height to 2 Hz for tall grass (≥ 1 m).
#[must_use]
pub fn blade_mode_hz(tallest_blade_m: f32) -> f32 {
    let h = if tallest_blade_m.is_finite() {
        tallest_blade_m.clamp(0.15, 1.0)
    } else {
        0.5
    };
    5.0 - 3.0 * (h - 0.15) / 0.85
}

/// The unit step response of a mode of `hz` and damping `zeta`, `tau` seconds after the step
/// (0 before it).
#[must_use]
pub fn step_response(tau: f32, hz: f32, zeta: f32) -> f32 {
    if !(tau.is_finite() && tau > 0.0) {
        return 0.0;
    }
    let omega = std::f32::consts::TAU * hz.max(1.0e-3);
    let z = zeta.clamp(0.0, 0.99);
    let wd = omega * (1.0 - z * z).sqrt();
    1.0 - (-z * omega * tau).exp() * ((wd * tau).cos() + z * omega / wd * (wd * tau).sin())
}

/// One front as the blades read it, in seconds and metres.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BladeFront {
    /// A point on the spawn line, world `[x, z]`.
    pub origin: [f32; 2],
    /// Unit travel direction, world `[x, z]`.
    pub direction: [f32; 2],
    /// The spawn time, seconds.
    pub spawn_s: f32,
    /// Front speed, m/s.
    pub speed: f32,
    /// Peak extra wind on the centre line, m/s.
    pub strength: f32,
    /// Gaussian standard deviation across the front, metres.
    pub lateral: f32,
    /// Leading edge to peak, metres.
    pub rise: f32,
    /// Decay length behind the peak, metres.
    pub decay: f32,
}

impl BladeFront {
    /// The blade view of a field front at `hz` ticks per second, times relative to `t0_tick`
    /// (the shader's clock origin, so `f32` keeps its precision).
    #[must_use]
    pub fn from_gust(g: &GustFront, hz: f32, t0_tick: u64) -> Self {
        let hz = hz.max(1.0e-3);
        let spawn = (g.spawn_tick as f64 - t0_tick as f64) / f64::from(hz);
        Self {
            origin: g.origin_m,
            direction: g.direction,
            spawn_s: spawn as f32,
            speed: g.speed_m_per_s.max(1.0e-3),
            strength: g.strength_m_per_s,
            lateral: g.lateral_extent_m.max(1.0e-3),
            rise: g.rise_m.max(0.1),
            decay: g.decay_m.max(0.1),
        }
    }

    /// The front's wind response at a blade (m/s seen through the blade's mode) at time `t_s`.
    #[must_use]
    pub fn response(&self, pos: [f32; 2], t_s: f32, hz: f32) -> f32 {
        let rx = pos[0] - self.origin[0];
        let rz = pos[1] - self.origin[1];
        let along = rx * self.direction[0] + rz * self.direction[1];
        let across = -rx * self.direction[1] + rz * self.direction[0];
        let lat = (-0.5 * (across / self.lateral) * (across / self.lateral)).exp();
        let arrive = self.spawn_s + (along + 0.5 * self.rise) / self.speed;
        let hold = (0.5 * self.rise + self.decay) / self.speed;
        let tau = t_s - arrive;
        self.strength * lat * (step_response(tau, hz, BLADE_ZETA) - step_response(tau - hold, hz, BLADE_ZETA))
    }
}

/// The gust lean of a blade at `pos`, `t_s`: radians along the world XZ direction it returns
/// (the sum of every front's response along its direction, clamped to [`BLADE_GUST_MAX_RAD`]).
#[must_use]
pub fn blade_gust_lean(fronts: &[BladeFront], pos: [f32; 2], t_s: f32, hz: f32) -> [f32; 2] {
    let mut v = [0.0f32; 2];
    for f in fronts.iter().take(GRASS_MAX_FRONTS) {
        let r = f.response(pos, t_s, hz) * BLADE_GUST_RAD_PER_M_S;
        v[0] += f.direction[0] * r;
        v[1] += f.direction[1] * r;
    }
    let len = (v[0] * v[0] + v[1] * v[1]).sqrt();
    if len > BLADE_GUST_MAX_RAD {
        let k = BLADE_GUST_MAX_RAD / len;
        v = [v[0] * k, v[1] * k];
    }
    v
}

/// The fronts as the grass shader's uniform words: three `vec4` per front (origin xz, direction
/// xz; spawn s, speed, strength, lateral; rise, decay, 0, 0), unused fronts zero (strength 0).
#[must_use]
pub fn gust_words(fronts: &[BladeFront]) -> [[f32; 4]; 3 * GRASS_MAX_FRONTS] {
    let mut out = [[0.0f32; 4]; 3 * GRASS_MAX_FRONTS];
    for (i, f) in fronts.iter().take(GRASS_MAX_FRONTS).enumerate() {
        out[3 * i] = [f.origin[0], f.origin[1], f.direction[0], f.direction[1]];
        out[3 * i + 1] = [f.spawn_s, f.speed, f.strength, f.lateral];
        out[3 * i + 2] = [f.rise, f.decay, 0.0, 0.0];
    }
    out
}

/// A blade root lifted and its up axis leaned by the world displacement field (spec 141 § 5.7):
/// the root rides the displacement, the blade's up follows the displaced ground normal. Returns
/// `(root, up)`; a zero motion returns the root and `+Y` unchanged (bit for bit).
#[must_use]
pub fn displaced_blade(root: [f32; 3], motion: &GroundMotion) -> ([f32; 3], [f32; 3]) {
    if motion.is_zero() {
        return (root, [0.0, 1.0, 0.0]);
    }
    let d = motion.displacement;
    let n = [-motion.slope[0], 1.0, -motion.slope[1]];
    let len = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
    (
        [root[0] + d[0], root[1] + d[1], root[2] + d[2]],
        [n[0] / len, n[1] / len, n[2] / len],
    )
}

/// The blade's single-mode base excitation from the ground's acceleration (spec 141 § 5.7):
/// a blade's tip lags a horizontal ground acceleration `a`, leaning by `−a / ω²` radians per metre
/// of height (the static response of a mode of `hz`), clamped like the gust lean.
#[must_use]
pub fn base_excitation_lean(motion: &GroundMotion, height_m: f32, hz: f32) -> [f32; 2] {
    let omega = std::f32::consts::TAU * hz.max(1.0e-3);
    let k = -1.0 / (omega * omega * height_m.max(0.01));
    let v = [motion.acceleration[0] * k, motion.acceleration[2] * k];
    let len = (v[0] * v[0] + v[1] * v[1]).sqrt();
    if len > BLADE_GUST_MAX_RAD {
        let s = BLADE_GUST_MAX_RAD / len;
        [v[0] * s, v[1] * s]
    } else {
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_response_settles_at_one() {
        assert_eq!(step_response(-1.0, 3.0, 0.3), 0.0);
        assert!((step_response(10.0, 3.0, 0.3) - 1.0).abs() < 1e-4);
        let peak = (0..1000)
            .map(|i| step_response(i as f32 * 0.001, 3.0, 0.3))
            .fold(0.0f32, f32::max);
        assert!(peak > 1.2, "an underdamped blade overshoots: {peak}");
    }

    #[test]
    fn mode_frequency_spans_two_to_five_hz() {
        assert_eq!(blade_mode_hz(0.05), 5.0);
        assert!((blade_mode_hz(1.5) - 2.0).abs() < 1e-6);
        let m = blade_mode_hz(0.5);
        assert!(m > 2.0 && m < 5.0);
    }

    #[test]
    fn zero_ground_motion_changes_nothing() {
        let (r, up) = displaced_blade([1.0, 2.0, 3.0], &GroundMotion::default());
        assert_eq!(r, [1.0, 2.0, 3.0]);
        assert_eq!(up, [0.0, 1.0, 0.0]);
        assert_eq!(
            base_excitation_lean(&GroundMotion::default(), 0.5, 3.0),
            [0.0, 0.0]
        );
        let m = GroundMotion {
            displacement: [0.0, 0.2, 0.0],
            slope: [0.1, 0.0],
            acceleration: [5.0, 0.0, 0.0],
        };
        let (r, up) = displaced_blade([0.0; 3], &m);
        assert_eq!(r[1], 0.2);
        assert!(up[0] < 0.0);
        assert!(
            base_excitation_lean(&m, 0.5, 3.0)[0] < 0.0,
            "the tip lags the ground"
        );
    }

    #[test]
    fn words_pack_three_vec4_per_front() {
        let f = BladeFront {
            origin: [1.0, 2.0],
            direction: [0.0, 1.0],
            spawn_s: 3.0,
            speed: 12.0,
            strength: 4.0,
            lateral: 200.0,
            rise: 15.0,
            decay: 60.0,
        };
        let w = gust_words(&[f]);
        assert_eq!(w[0], [1.0, 2.0, 0.0, 1.0]);
        assert_eq!(w[1], [3.0, 12.0, 4.0, 200.0]);
        assert_eq!(w[2], [15.0, 60.0, 0.0, 0.0]);
        assert_eq!(w[3], [0.0; 4]);
    }
}
