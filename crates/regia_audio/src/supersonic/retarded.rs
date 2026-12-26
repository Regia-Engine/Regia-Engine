// SPDX-License-Identifier: MPL-2.0
//! Causal retarded-time propagation solver and Mach-cone geometry (`docs/specs/16-audio.md` § 3h).
//!
//! Solves the acoustic retarded-time equation `g(tau; t) = t - tau - ||x_l(t) - x_s(tau)|| / c = 0`
//! (`tau <= t`) over a recorded piecewise-linear trajectory history in `f64` precision.
//!
//! Physics references (public):
//! - P. M. Morse & K. U. Ingard, *Theoretical Acoustics* (McGraw-Hill, 1968), Ch. 11: moving
//!   acoustic sources, supersonic sound cone, dual causal roots inside the cone, and time reversal
//!   of the approaching supersonic branch (`d(tau)/dt = (1 - M_l,r) / (1 - M_s,r) < 0` when
//!   `M_s,r > 1`).
//! - A. D. Pierce, *Acoustics: An Introduction to Its Physical Principles and Applications*,
//!   3rd ed. (Springer, 2019), Ch. 9: Mach cone half-angle `mu = asin(1 / M)` and caustic crossing.

use std::collections::VecDeque;

use regia_core::math::Vec3;
use regia_ecs::prelude::*;
use serde::{Deserialize, Serialize};

/// Maximum number of concurrent retarded-time acoustic arrivals tracked per emitter.
pub const MAX_RETARDED_ARRIVALS: usize = 4;

/// Magnitude clamp on the signed Doppler rate `|d(tau)/dt|` near a Mach-cone caustic (`M_r -> 1`).
pub const MAX_SUPERSONIC_DOPPLER_RATE: f32 = 4.0;

/// Minimum magnitude of the signed Doppler rate so a receding voice stays well-conditioned.
pub const MIN_SUPERSONIC_DOPPLER_RATE: f32 = 0.2;

/// Where the listener lies relative to a moving source's Mach cone.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, Reflect)]
#[reflect(Default)]
pub enum MachConeState {
    /// The source is subsonic (and no past supersonic shock is pending or crossing).
    #[default]
    Subsonic,
    /// Supersonic source, and the listener is ahead of / outside the Mach cone (silent:
    /// no causal supersonic wavefront has reached the listener yet).
    AheadOfCone,
    /// The listener is crossing the Mach cone shock front right now.
    OnCone,
    /// The listener is inside / behind the Mach cone (hearing retarded arrivals, including
    /// the time-reversed approaching branch while it remains in trajectory history).
    InsideCone,
}

impl MachConeState {
    /// Lower-case protocol name reported by `audio.supersonic_state` and `audio.arrival_time`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Subsonic => "subsonic",
            Self::AheadOfCone => "ahead_of_cone",
            Self::OnCone => "on_cone",
            Self::InsideCone => "inside_cone",
        }
    }
}

/// One chronological trajectory point recorded for retarded-time lookup.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TrajectorySample {
    /// Emission time on the audio simulation clock, seconds.
    pub time_secs: f64,
    /// World-space position at `time_secs`, meters.
    pub position: Vec3,
    /// World-space velocity at `time_secs`, m/s.
    pub velocity: Vec3,
    /// Source facing unit vector at `time_secs` (for directional emitter cones).
    pub forward: Vec3,
}

/// Bounded chronological history of a source's positions and velocities.
#[derive(Clone, Debug)]
pub struct TrajectoryHistory {
    samples: VecDeque<TrajectorySample>,
    max_age_secs: f64,
    max_samples: usize,
    spawn_time_secs: Option<f64>,
}

impl Default for TrajectoryHistory {
    fn default() -> Self {
        Self::with_limits(60.0, 4096)
    }
}

impl TrajectoryHistory {
    /// Creates an empty history retaining up to `max_age_secs` seconds and `max_samples` points.
    #[must_use]
    pub fn with_limits(max_age_secs: f64, max_samples: usize) -> Self {
        let cap = max_samples.clamp(16, 16_384);
        Self {
            samples: VecDeque::with_capacity(cap),
            max_age_secs: if max_age_secs.is_finite() {
                max_age_secs.clamp(1.0, 300.0)
            } else {
                60.0
            },
            max_samples: cap,
            spawn_time_secs: None,
        }
    }

    /// Updates the history retention window in seconds.
    pub fn set_max_age_secs(&mut self, max_age_secs: f64) {
        if max_age_secs.is_finite() {
            self.max_age_secs = max_age_secs.clamp(1.0, 300.0);
        }
    }

    /// Time of the very first sample ever recorded for this source.
    #[must_use]
    pub fn spawn_time_secs(&self) -> Option<f64> {
        self.spawn_time_secs
    }

    /// Number of stored trajectory samples.
    #[must_use]
    pub fn len(&self) -> usize {
        self.samples.len()
    }

    /// True when no trajectory sample has been recorded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    /// Oldest retained sample, if any.
    #[must_use]
    pub fn first(&self) -> Option<&TrajectorySample> {
        self.samples.front()
    }

    /// Most recent sample, if any.
    #[must_use]
    pub fn last(&self) -> Option<&TrajectorySample> {
        self.samples.back()
    }

    /// Appends a new sample, coalescing stationary spans and pruning samples older than
    /// `max_age_secs`.
    pub fn push(&mut self, sample: TrajectorySample) {
        if !sample.time_secs.is_finite() || !sample.position.is_finite() || !sample.velocity.is_finite() {
            return;
        }
        if self.spawn_time_secs.is_none() {
            self.spawn_time_secs = Some(sample.time_secs);
        }
        let prev_copy = if self.samples.len() >= 2 {
            self.samples.get(self.samples.len() - 2).copied()
        } else {
            None
        };
        if let Some(last) = self.samples.back_mut() {
            if sample.time_secs < last.time_secs {
                return;
            }
            if (sample.time_secs - last.time_secs).abs() < 1e-9 {
                *last = sample;
                return;
            }
            // Coalesce consecutive identical stationary points so a fixed distant source stays
            // at two samples across arbitrarily long spans.
            if let Some(prev) = prev_copy {
                let stationary = prev.position == last.position
                    && last.position == sample.position
                    && prev.velocity == Vec3::ZERO
                    && last.velocity == Vec3::ZERO
                    && sample.velocity == Vec3::ZERO
                    && prev.forward == last.forward
                    && last.forward == sample.forward;
                if stationary {
                    *last = sample;
                    return;
                }
            }
        }
        if self.samples.len() >= self.max_samples {
            self.samples.pop_front();
        }
        self.samples.push_back(sample);
        let cutoff = sample.time_secs - self.max_age_secs;
        while self.samples.len() > 2 && self.samples[1].time_secs < cutoff {
            self.samples.pop_front();
        }
    }

    /// Shifts every stored position by `-shift` after a world origin rebase (spec 78 § 12.2).
    pub fn shift_origin(&mut self, shift: Vec3) {
        if !shift.is_finite() {
            return;
        }
        for sample in &mut self.samples {
            sample.position -= shift;
        }
    }
}

/// One causal retarded-time arrival reaching the listener at the current reception time.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct RetardedRoot {
    /// Emission time `tau` at which this wavefront left the source, seconds.
    pub emission_time_secs: f64,
    /// Propagation delay `t - tau`, seconds.
    pub delay_secs: f64,
    /// Source world position at emission time `tau`.
    pub emission_position: Vec3,
    /// Source world velocity at emission time `tau`, m/s.
    pub emission_velocity: Vec3,
    /// Source facing unit vector at emission time `tau`.
    pub emission_forward: Vec3,
    /// Propagation distance `||x_l(t) - x_s(tau)|| = c * delay_secs`, meters.
    pub distance_m: f32,
    /// Source radial approach Mach number `v_s(tau) . n_hat / c` at emission (`> 1` on the
    /// time-reversed branch).
    pub radial_mach: f32,
    /// Unclamped signed physical Doppler rate `d(tau)/dt = (1 - M_l,r) / (1 - M_s,r)`.
    /// Positive for forward playback, negative for time-reversed playback inside the Mach cone.
    pub raw_doppler_rate: f32,
    /// Bounded signed playback rate handed to the audio resampler (`[-MAX, +MAX]`, sign preserved).
    pub clamped_doppler_rate: f32,
    /// True when this arrival belongs to the approaching supersonic branch (`d(tau)/dt < 0`),
    /// where sound emitted later reaches the listener before sound emitted earlier.
    pub time_reversed: bool,
}

/// A supersonic caustic (Mach-cone wavefront emission point) found along a trajectory segment.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CausticCrossing {
    /// Emission time `tau_c` on the trajectory where the radial Mach number equals `1`.
    pub emission_time_secs: f64,
    /// Exact reception time `t_boom` when this shock wavefront reaches the listener.
    pub arrival_time_secs: f64,
    /// Propagation delay `t_boom - tau_c`, seconds.
    pub delay_secs: f64,
    /// Source world position at `tau_c`.
    pub emission_position: Vec3,
    /// Source speed `||v_s(tau_c)||` at emission, m/s.
    pub speed_mps: f32,
    /// Mach number `speed_mps / c` at emission (`> 1`).
    pub mach_number: f32,
    /// Propagation distance from `emission_position` to listener at `t_boom`, meters.
    pub propagation_distance_m: f32,
}

/// Exact `f64` dot product of two 3-vectors.
#[inline]
fn dot3(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

#[inline]
fn to_f64_3(v: Vec3) -> [f64; 3] {
    [f64::from(v.x), f64::from(v.y), f64::from(v.z)]
}

#[inline]
fn sub3(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

#[inline]
fn add_scaled3(a: [f64; 3], b: [f64; 3], s: f64) -> [f64; 3] {
    [a[0] + b[0] * s, a[1] + b[1] * s, a[2] + b[2] * s]
}

#[inline]
fn len3(a: [f64; 3]) -> f64 {
    dot3(a, a).sqrt()
}

/// Evaluates `g(tau; t) = t - tau - ||x_l - x_s|| / c`.
#[inline]
fn retarded_residual(t: f64, tau: f64, x_s: [f64; 3], x_l: [f64; 3], c: f64) -> f64 {
    t - tau - len3(sub3(x_l, x_s)) / c
}

/// Inputs for computing signed physical and bounded Doppler rates at a causal root.
struct RootEvalInput {
    t: f64,
    tau: f64,
    x_s: [f64; 3],
    v_s: [f64; 3],
    forward: Vec3,
    x_l: [f64; 3],
    v_l: [f64; 3],
    c: f64,
    doppler_factor: f32,
    force_reversed: Option<bool>,
}

/// Computes signed physical and bounded Doppler rates at a causal root.
fn evaluate_root(input: RootEvalInput) -> RetardedRoot {
    let RootEvalInput {
        t,
        tau,
        x_s,
        v_s,
        forward,
        x_l,
        v_l,
        c,
        doppler_factor,
        force_reversed,
    } = input;
    let delay = (t - tau).max(0.0);
    let to_listener = sub3(x_l, x_s);
    let dist = len3(to_listener);
    let (radial_mach, raw_rate, clamped_rate, time_reversed) = if dist > 1e-6 && c > 1.0 {
        let inv_d = 1.0 / dist;
        let n_hat = [
            to_listener[0] * inv_d,
            to_listener[1] * inv_d,
            to_listener[2] * inv_d,
        ];
        let v_s_approach = dot3(v_s, n_hat);
        let v_l_recede = dot3(v_l, n_hat);
        let m_r = v_s_approach / c;
        let m_l = v_l_recede / c;
        let factor = if doppler_factor.is_finite() {
            f64::from(doppler_factor.max(0.0))
        } else {
            1.0
        };
        if factor <= 0.0 {
            let rev = force_reversed.unwrap_or(m_r > 1.0);
            let sign = if rev { -1.0 } else { 1.0 };
            (m_r as f32, sign, sign, rev)
        } else {
            let num = (1.0 - factor * m_l).max(0.05);
            let denom = 1.0 - factor * m_r;
            let rev = force_reversed.unwrap_or(denom < 0.0);
            let sign = if rev { -1.0_f64 } else { 1.0_f64 };
            let raw = if denom.abs() < 1e-6 {
                sign * f64::from(MAX_SUPERSONIC_DOPPLER_RATE) * 100.0
            } else {
                let r = num / denom;
                // Keep sign consistent with the branch topology when near a caustic.
                if (r < 0.0) != rev {
                    sign * f64::from(MAX_SUPERSONIC_DOPPLER_RATE)
                } else {
                    r
                }
            };
            let mag = raw.abs().clamp(
                f64::from(MIN_SUPERSONIC_DOPPLER_RATE),
                f64::from(MAX_SUPERSONIC_DOPPLER_RATE),
            );
            (m_r as f32, raw as f32, (sign * mag) as f32, rev)
        }
    } else {
        (0.0, 1.0, 1.0, false)
    };

    RetardedRoot {
        emission_time_secs: tau,
        delay_secs: delay,
        emission_position: Vec3::new(x_s[0] as f32, x_s[1] as f32, x_s[2] as f32),
        emission_velocity: Vec3::new(v_s[0] as f32, v_s[1] as f32, v_s[2] as f32),
        emission_forward: forward,
        distance_m: dist as f32,
        radial_mach,
        raw_doppler_rate: raw_rate,
        clamped_doppler_rate: clamped_rate,
        time_reversed,
    }
}

/// Finds all causal retarded-time roots `tau <= t` along `history` for a listener at
/// `(listener_pos, listener_vel)` at time `t`, writing up to [`MAX_RETARDED_ARRIVALS`] into `out`.
///
/// The solver walks every piecewise-linear segment `[tau_i, tau_{i+1}]` in closed quadratic form
/// so supersonic fold bifurcations (two roots born inside one segment) are never missed.
pub fn solve_retarded_roots(
    history: &TrajectoryHistory,
    t: f64,
    listener_pos: Vec3,
    listener_vel: Vec3,
    speed_of_sound: f32,
    doppler_factor: f32,
    out: &mut Vec<RetardedRoot>,
) {
    out.clear();
    if !t.is_finite()
        || !listener_pos.is_finite()
        || !speed_of_sound.is_finite()
        || speed_of_sound <= 1.0
        || history.is_empty()
    {
        return;
    }
    let c = f64::from(speed_of_sound);
    let x_l = to_f64_3(listener_pos);
    let v_l = if listener_vel.is_finite() {
        to_f64_3(listener_vel)
    } else {
        [0.0; 3]
    };

    // Single-sample degenerate case (e.g. first frame at listener position).
    if history.samples.len() == 1 {
        let s = history.samples[0];
        if s.time_secs <= t {
            let x_s = to_f64_3(s.position);
            let g = retarded_residual(t, s.time_secs, x_s, x_l, c);
            if g.abs() <= 1e-6 {
                out.push(evaluate_root(RootEvalInput {
                    t,
                    tau: s.time_secs,
                    x_s,
                    v_s: to_f64_3(s.velocity),
                    forward: s.forward,
                    x_l,
                    v_l,
                    c,
                    doppler_factor,
                    force_reversed: None,
                }));
            }
        }
        return;
    }

    let c2 = c * c;
    let eps_u = 1e-9;

    // Walk chronologically from oldest to newest so deduplication at shared segment vertices
    // stays deterministic.
    for i in 0..history.samples.len() - 1 {
        let s0 = history.samples[i];
        let s1 = history.samples[i + 1];
        if s0.time_secs > t {
            break;
        }
        let dt_seg = s1.time_secs - s0.time_secs;
        if dt_seg <= 1e-12 {
            continue;
        }
        let u_max = (t - s0.time_secs).min(dt_seg);
        if u_max < 0.0 {
            continue;
        }
        let x0 = to_f64_3(s0.position);
        let x1 = to_f64_3(s1.position);
        let v_seg = [
            (x1[0] - x0[0]) / dt_seg,
            (x1[1] - x0[1]) / dt_seg,
            (x1[2] - x0[2]) / dt_seg,
        ];
        let v2 = dot3(v_seg, v_seg);
        let t0 = t - s0.time_secs;
        let d0 = sub3(x0, x_l);
        let g0 = retarded_residual(t, s0.time_secs, x0, x_l, c);
        let x_end = add_scaled3(x0, v_seg, u_max);
        let g1 = retarded_residual(t, s0.time_secs + u_max, x_end, x_l, c);

        // Quick rejection for subsonic segments: g(tau) is strictly decreasing, so a root exists
        // in [0, u_max] iff g0 >= -eps and g1 <= eps.
        let a = v2 - c2;
        if a < -1e-6 * c2 && (g0 < -1e-9 || g1 > 1e-9) {
            continue;
        }

        let b = dot3(d0, v_seg) + c2 * t0;
        let k = dot3(d0, d0) - c2 * t0 * t0;

        let mut candidates: [(f64, Option<bool>); 2] = [(f64::NAN, None); 2];
        let mut count = 0usize;

        if a.abs() <= 1e-6 * c2 {
            if b.abs() > 1e-12 {
                let u = -k / (2.0 * b);
                candidates[0] = (u, None);
                count = 1;
            }
        } else {
            let disc = b * b - a * k;
            if disc >= -1e-10 * (b * b + (a * k).abs() + 1.0) {
                let sd = disc.max(0.0).sqrt();
                if a > 0.0 {
                    // Supersonic segment: u_early crosses g from - to + (time-reversed!),
                    // u_late crosses g from + to - (forward!).
                    let u_early = (-b - sd) / a;
                    let u_late = (-b + sd) / a;
                    candidates[0] = (u_early, Some(true));
                    count = 1;
                    if (u_late - u_early).abs() > 1e-9 {
                        candidates[1] = (u_late, Some(false));
                        count = 2;
                    }
                } else {
                    // Subsonic segment (a < 0): only the root with u <= t0 and g' < 0 is physical.
                    let u1 = (-b - sd) / a;
                    let u2 = (-b + sd) / a;
                    candidates[0] = (u1, Some(false));
                    candidates[1] = (u2, Some(false));
                    count = 2;
                }
            }
        }

        for &(u_raw, forced_rev) in &candidates[..count] {
            if !u_raw.is_finite() || u_raw < -eps_u || u_raw > u_max + eps_u {
                continue;
            }
            let u = u_raw.clamp(0.0, u_max);
            let tau = s0.time_secs + u;
            if tau > t + 1e-9 {
                continue;
            }
            let x_s = add_scaled3(x0, v_seg, u);
            // Verify causality (reject extraneous negative-delay branch of squared equation).
            let res = retarded_residual(t, tau, x_s, x_l, c);
            if res.abs() > 1e-3 {
                continue;
            }
            // Deduplicate roots sitting on a shared segment vertex.
            if out
                .iter()
                .any(|existing| (existing.emission_time_secs - tau).abs() < 1e-5)
            {
                continue;
            }
            let frac = (u / dt_seg).clamp(0.0, 1.0) as f32;
            let forward = s0.forward.lerp(s1.forward, frac).normalize_or_zero();
            // Use the chord velocity for consistency with the piecewise-linear position curve,
            // falling back to interpolated explicit velocity when the chord matches smoothly.
            let v_eval = if v2 > 1e-8 {
                v_seg
            } else {
                to_f64_3(s0.velocity.lerp(s1.velocity, frac))
            };
            let root = evaluate_root(RootEvalInput {
                t,
                tau,
                x_s,
                v_s: v_eval,
                forward,
                x_l,
                v_l,
                c,
                doppler_factor,
                force_reversed: forced_rev,
            });
            out.push(root);
        }
    }

    // Sort newest emission first (forward receding branch first, reversed approaching branch second),
    // and keep the strongest / closest arrivals within the cap.
    if out.len() > MAX_RETARDED_ARRIVALS {
        out.sort_by(|a, b| a.distance_m.total_cmp(&b.distance_m));
        out.truncate(MAX_RETARDED_ARRIVALS);
    }
    out.sort_by(|a, b| b.emission_time_secs.total_cmp(&a.emission_time_secs));
}

/// Finds the exact arrival time `t_arr >= tau_c` of a spherical wavefront emitted at `(tau_c, x_c)`
/// reaching a listener moving linearly `x_l(t) = x_l0 + v_l * (t - t_ref)` (in `f64`).
///
/// Solves `||x_l0 + v_l*(t - t_ref) - x_c|| = c * (t - tau_c)` for `t >= tau_c`.
#[must_use]
pub fn sphere_arrival_time(
    tau_c: f64,
    x_c: [f64; 3],
    t_ref: f64,
    x_l0: [f64; 3],
    v_l: [f64; 3],
    c: f64,
) -> Option<f64> {
    if !tau_c.is_finite() || !t_ref.is_finite() || !c.is_finite() || c <= 1.0 {
        return None;
    }
    // Rewrite relative to `dt_l = t - tau_c >= 0`:
    // x_l(tau_c + dt_l) - x_c = (x_l0 - v_l * (t_ref - tau_c) - x_c) + v_l * dt_l = d + v_l * dt_l.
    let x_l_at_tau = add_scaled3(x_l0, v_l, tau_c - t_ref);
    let d = sub3(x_l_at_tau, x_c);
    let vl2 = dot3(v_l, v_l);
    let c2 = c * c;
    let a = vl2 - c2;
    let b = dot3(d, v_l);
    let k = dot3(d, d);
    if a.abs() <= 1e-8 * c2 {
        if b.abs() > 1e-12 {
            let dt = -k / (2.0 * b);
            return (dt.is_finite() && dt >= 0.0).then_some(tau_c + dt);
        }
        return (k <= 1e-12).then_some(tau_c);
    }
    let disc = b * b - a * k;
    if disc < 0.0 {
        return None;
    }
    let sd = disc.sqrt();
    let r1 = (-b - sd) / a;
    let r2 = (-b + sd) / a;
    // Smallest non-negative causal travel time `dt >= 0`.
    let mut best = f64::INFINITY;
    for r in [r1, r2] {
        if r.is_finite() && r >= -1e-9 {
            let r = r.max(0.0);
            let pos = add_scaled3(x_l_at_tau, v_l, r);
            if (len3(sub3(pos, x_c)) - c * r).abs() <= 1e-2 + 1e-4 * c * r && r < best {
                best = r;
            }
        }
    }
    best.is_finite().then_some(tau_c + best)
}

/// Finds every supersonic caustic (local minimum of arrival time `t_arr(tau)` where radial Mach
/// number `M_r(tau) = 1`) already emitted in `history`, relative to a listener at
/// `(listener_pos, listener_vel)` at reference time `t_ref`.
///
/// A caustic emitted on a supersonic segment `[tau_0, tau_1]` occurs where the source-to-listener
/// ray satisfies `cos(theta) = c / v = 1 / M`, i.e., `d(t_arr)/d(tau) = 0`.
pub fn find_history_caustics(
    history: &TrajectoryHistory,
    t_ref: f64,
    listener_pos: Vec3,
    listener_vel: Vec3,
    speed_of_sound: f32,
    out: &mut Vec<CausticCrossing>,
) {
    out.clear();
    if history.samples.len() < 2
        || !t_ref.is_finite()
        || !listener_pos.is_finite()
        || !speed_of_sound.is_finite()
        || speed_of_sound <= 1.0
    {
        return;
    }
    let c = f64::from(speed_of_sound);
    let x_l0 = to_f64_3(listener_pos);
    let v_l = if listener_vel.is_finite() {
        to_f64_3(listener_vel)
    } else {
        [0.0; 3]
    };

    for i in 0..history.samples.len() - 1 {
        let s0 = history.samples[i];
        let s1 = history.samples[i + 1];
        let dt_seg = s1.time_secs - s0.time_secs;
        if dt_seg <= 1e-12 {
            continue;
        }
        let x0 = to_f64_3(s0.position);
        let x1 = to_f64_3(s1.position);
        let v = [
            (x1[0] - x0[0]) / dt_seg,
            (x1[1] - x0[1]) / dt_seg,
            (x1[2] - x0[2]) / dt_seg,
        ];
        let speed = len3(v);
        if speed <= c * 1.001 {
            continue;
        }
        let mach = speed / c;
        let inv_v = 1.0 / speed;
        let v_hat = [v[0] * inv_v, v[1] * inv_v, v[2] * inv_v];

        // First solve against listener at `t_ref`, then refine 3 iterations against
        // `x_l(t_boom)` for moving-listener accuracy (sub-millisecond even at 200 m/s).
        let mut x_l_est = x_l0;
        let mut u_caustic = f64::NAN;
        let mut t_boom = f64::NAN;
        for _ in 0..4 {
            let p0 = sub3(x0, x_l_est);
            let s0_along = dot3(p0, v_hat);
            let p_perp = add_scaled3(p0, v_hat, -s0_along);
            let h = len3(p_perp);
            let beta = (mach * mach - 1.0).sqrt();
            // Caustic emission lies at s_emit = -h / beta (before closest approach).
            let s_emit = -h / beta;
            let u = (s_emit - s0_along) / speed;
            u_caustic = u;
            let x_c = add_scaled3(x0, v, u.clamp(0.0, dt_seg));
            let tau_c = s0.time_secs + u.clamp(0.0, dt_seg);
            if let Some(t_arr) = sphere_arrival_time(tau_c, x_c, t_ref, x_l0, v_l, c) {
                t_boom = t_arr;
                x_l_est = add_scaled3(x_l0, v_l, t_arr - t_ref);
            } else {
                t_boom = f64::NAN;
                break;
            }
        }
        if !u_caustic.is_finite() || !t_boom.is_finite() {
            continue;
        }
        // Accept interior caustics of this segment (or exact endpoint caustics once).
        if u_caustic < -1e-6 || u_caustic > dt_seg + 1e-6 {
            continue;
        }
        let u = u_caustic.clamp(0.0, dt_seg);
        let tau_c = s0.time_secs + u;
        if out.iter().any(|c0| (c0.emission_time_secs - tau_c).abs() < 1e-4) {
            continue;
        }
        let x_c = add_scaled3(x0, v, u);
        let x_l_at_boom = add_scaled3(x_l0, v_l, t_boom - t_ref);
        let dist = len3(sub3(x_l_at_boom, x_c));
        let delay = (t_boom - tau_c).max(0.0);
        out.push(CausticCrossing {
            emission_time_secs: tau_c,
            arrival_time_secs: t_boom,
            delay_secs: delay,
            emission_position: Vec3::new(x_c[0] as f32, x_c[1] as f32, x_c[2] as f32),
            speed_mps: speed as f32,
            mach_number: mach as f32,
            propagation_distance_m: dist as f32,
        });
    }

    // Also catch caustics that occur right at a vertex between two segments (e.g. a decelerating
    // or curving supersonic body whose radial Mach number crosses 1.0 across a velocity change).
    if history.samples.len() >= 3 {
        for i in 1..history.samples.len() - 1 {
            let s_prev = history.samples[i - 1];
            let s_curr = history.samples[i];
            let s_next = history.samples[i + 1];
            let dt_in = s_curr.time_secs - s_prev.time_secs;
            let dt_out = s_next.time_secs - s_curr.time_secs;
            if dt_in <= 1e-12 || dt_out <= 1e-12 {
                continue;
            }
            let x_prev = to_f64_3(s_prev.position);
            let x_curr = to_f64_3(s_curr.position);
            let x_next = to_f64_3(s_next.position);
            let v_in = [
                (x_curr[0] - x_prev[0]) / dt_in,
                (x_curr[1] - x_prev[1]) / dt_in,
                (x_curr[2] - x_prev[2]) / dt_in,
            ];
            let speed_in = len3(v_in);
            if speed_in <= c * 1.001 {
                continue;
            }
            let v_out = [
                (x_next[0] - x_curr[0]) / dt_out,
                (x_next[1] - x_curr[1]) / dt_out,
                (x_next[2] - x_curr[2]) / dt_out,
            ];
            let Some(t_boom) = sphere_arrival_time(s_curr.time_secs, x_curr, t_ref, x_l0, v_l, c) else {
                continue;
            };
            let x_l_at_boom = add_scaled3(x_l0, v_l, t_boom - t_ref);
            let to_l = sub3(x_l_at_boom, x_curr);
            let dist = len3(to_l);
            if dist <= 1e-6 {
                continue;
            }
            let inv_d = 1.0 / dist;
            let n_hat = [to_l[0] * inv_d, to_l[1] * inv_d, to_l[2] * inv_d];
            let mr_in = dot3(v_in, n_hat) / c;
            let mr_out = dot3(v_out, n_hat) / c;
            if mr_in >= 1.0 && mr_out < 1.0 {
                let tau_c = s_curr.time_secs;
                if out.iter().any(|c0| (c0.emission_time_secs - tau_c).abs() < 5e-3) {
                    continue;
                }
                let speed_eval = 0.5 * (speed_in + len3(v_out)).max(speed_in);
                out.push(CausticCrossing {
                    emission_time_secs: tau_c,
                    arrival_time_secs: t_boom,
                    delay_secs: (t_boom - tau_c).max(0.0),
                    emission_position: s_curr.position,
                    speed_mps: speed_eval as f32,
                    mach_number: (speed_eval / c) as f32,
                    propagation_distance_m: dist as f32,
                });
            }
        }
    }
    out.sort_by(|a, b| a.arrival_time_secs.total_cmp(&b.arrival_time_secs));
}

/// Analytic constant-velocity Mach-cone query for a source currently at `(src_pos, src_vel)` at
/// time `t_now` relative to a listener at `(listener_pos, listener_vel)` in a medium with
/// `speed_of_sound`.
///
/// Returns `(cone_state, caustic)` where `caustic` gives the exact Mach-cone crossing (either in
/// the future while `AheadOfCone` or in the past while `InsideCone`). Returns
/// `(MachConeState::Subsonic, None)` when the source is subsonic or the medium carries no sound.
#[must_use]
pub fn analytic_mach_cone(
    t_now: f64,
    src_pos: Vec3,
    src_vel: Vec3,
    listener_pos: Vec3,
    listener_vel: Vec3,
    speed_of_sound: f32,
) -> (MachConeState, Option<CausticCrossing>) {
    if !t_now.is_finite()
        || !src_pos.is_finite()
        || !src_vel.is_finite()
        || !listener_pos.is_finite()
        || !speed_of_sound.is_finite()
        || speed_of_sound <= 1.0
    {
        return (MachConeState::Subsonic, None);
    }
    let c = f64::from(speed_of_sound);
    let v = to_f64_3(src_vel);
    let speed = len3(v);
    if speed <= c * 1.001 {
        return (MachConeState::Subsonic, None);
    }
    let mach = speed / c;
    let beta = (mach * mach - 1.0).sqrt();
    let inv_v = 1.0 / speed;
    let v_hat = [v[0] * inv_v, v[1] * inv_v, v[2] * inv_v];

    let x_s0 = to_f64_3(src_pos);
    let x_l0 = to_f64_3(listener_pos);
    let v_l = if listener_vel.is_finite() {
        to_f64_3(listener_vel)
    } else {
        [0.0; 3]
    };

    // Fixed-point refinement for a moving listener: solve the cone crossing `t_boom` using
    // `x_l(t_boom) = x_l0 + v_l * (t_boom - t_now)`.
    let mut x_l_est = x_l0;
    let mut t_boom = t_now;
    let mut tau_c = t_now;
    let mut x_c = x_s0;
    for _ in 0..6 {
        let p = sub3(x_s0, x_l_est);
        let s_now = dot3(p, v_hat);
        let p_perp = add_scaled3(p, v_hat, -s_now);
        let h = len3(p_perp);
        let s_boom = h * beta;
        let s_emit = -h / beta;
        t_boom = t_now + (s_boom - s_now) / speed;
        tau_c = t_now + (s_emit - s_now) / speed;
        x_c = add_scaled3(x_s0, v, tau_c - t_now);
        let next_xl = add_scaled3(x_l0, v_l, t_boom - t_now);
        if len3(sub3(next_xl, x_l_est)) < 1e-6 {
            x_l_est = next_xl;
            break;
        }
        x_l_est = next_xl;
    }

    let dist = len3(sub3(x_l_est, x_c));
    let delay = (t_boom - tau_c).max(0.0);
    let delta_to_boom = t_boom - t_now;
    let state = if delta_to_boom.abs() <= 0.025 {
        MachConeState::OnCone
    } else if delta_to_boom > 0.0 {
        MachConeState::AheadOfCone
    } else {
        MachConeState::InsideCone
    };
    (
        state,
        Some(CausticCrossing {
            emission_time_secs: tau_c,
            arrival_time_secs: t_boom,
            delay_secs: delay,
            emission_position: Vec3::new(x_c[0] as f32, x_c[1] as f32, x_c[2] as f32),
            speed_mps: speed as f32,
            mach_number: mach as f32,
            propagation_distance_m: dist as f32,
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spatial::SPEED_OF_SOUND;

    #[test]
    fn analytic_600_mps_at_1km_matches_closed_form() {
        let c = f64::from(SPEED_OF_SOUND);
        let v = 600.0_f64;
        let h = 1_000.0_f64;
        let m = v / c;
        let expected_boom = 2_000.0 / v + h * (m * m - 1.0).sqrt() / v;
        let (state, caustic) = analytic_mach_cone(
            0.0,
            Vec3::new(-2_000.0, 0.0, 1_000.0),
            Vec3::new(600.0, 0.0, 0.0),
            Vec3::ZERO,
            Vec3::ZERO,
            SPEED_OF_SOUND,
        );
        assert_eq!(state, MachConeState::AheadOfCone);
        let caustic = caustic.expect("supersonic caustic");
        assert!(
            (caustic.arrival_time_secs - expected_boom).abs() < 1e-6,
            "{} vs {expected_boom}",
            caustic.arrival_time_secs
        );
        assert!((caustic.mach_number - m as f32).abs() < 1e-4);
    }

    #[test]
    fn segment_solver_gives_zero_roots_ahead_and_forward_plus_reversed_inside_cone() {
        let mut hist = TrajectoryHistory::default();
        let v = Vec3::new(600.0, 0.0, 0.0);
        for step in 0..=480 {
            let t = step as f64 / 60.0;
            hist.push(TrajectorySample {
                time_secs: t,
                position: Vec3::new(-2_000.0 + 600.0 * t as f32, 0.0, 1_000.0),
                velocity: v,
                forward: Vec3::X,
            });
        }
        let mut roots = Vec::new();
        // At t = 4.0 s (source already passed CPA at 3.33 s, boom arrives at 5.722 s): SILENT!
        solve_retarded_roots(
            &hist,
            4.0,
            Vec3::ZERO,
            Vec3::ZERO,
            SPEED_OF_SOUND,
            1.0,
            &mut roots,
        );
        assert!(
            roots.is_empty(),
            "must be silent ahead of cone at t=4.0 s: {roots:?}"
        );

        // At t = 6.2 s (inside Mach cone): two roots — forward (positive rate) and reversed (negative rate)!
        solve_retarded_roots(
            &hist,
            6.2,
            Vec3::ZERO,
            Vec3::ZERO,
            SPEED_OF_SOUND,
            1.0,
            &mut roots,
        );
        assert_eq!(roots.len(), 2, "two branches inside Mach cone: {roots:?}");
        assert!(!roots[0].time_reversed && roots[0].raw_doppler_rate > 0.0);
        assert!(roots[1].time_reversed && roots[1].raw_doppler_rate < 0.0);
        assert!(roots[0].emission_time_secs > roots[1].emission_time_secs);

        // Verify the reversed branch's emission time DECREASES as observation time increases!
        let tau_rev_62 = roots[1].emission_time_secs;
        let tau_fwd_62 = roots[0].emission_time_secs;
        solve_retarded_roots(
            &hist,
            6.4,
            Vec3::ZERO,
            Vec3::ZERO,
            SPEED_OF_SOUND,
            1.0,
            &mut roots,
        );
        assert_eq!(roots.len(), 2);
        assert!(
            roots[0].emission_time_secs > tau_fwd_62,
            "forward branch advances"
        );
        assert!(
            roots[1].emission_time_secs < tau_rev_62,
            "reversed branch runs backwards"
        );
    }

    #[test]
    fn subsonic_150_mps_matches_exact_openal_doppler() {
        let mut hist = TrajectoryHistory::default();
        for step in 0..=240 {
            let t = step as f64 / 60.0;
            hist.push(TrajectorySample {
                time_secs: t,
                position: Vec3::new(-450.0 + 150.0 * t as f32, 0.0, 0.0),
                velocity: Vec3::new(150.0, 0.0, 0.0),
                forward: Vec3::X,
            });
        }
        let mut roots = Vec::new();
        // Approaching at t = 2.0 s (source at -150 m; emission at tau < 2.0 still on -X axis).
        solve_retarded_roots(
            &hist,
            2.0,
            Vec3::ZERO,
            Vec3::ZERO,
            SPEED_OF_SOUND,
            1.0,
            &mut roots,
        );
        assert_eq!(roots.len(), 1);
        assert!(!roots[0].time_reversed);
        let expected = SPEED_OF_SOUND / (SPEED_OF_SOUND - 150.0);
        assert!((roots[0].raw_doppler_rate - expected).abs() < 1e-4);

        // No caustics anywhere for subsonic flight.
        let mut caustics = Vec::new();
        find_history_caustics(&hist, 2.0, Vec3::ZERO, Vec3::ZERO, SPEED_OF_SOUND, &mut caustics);
        assert!(caustics.is_empty());
    }
}
