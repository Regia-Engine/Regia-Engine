// SPDX-License-Identifier: MPL-2.0
//! T0, the stateless analytic tier (spec 141 § 4.5): no compute and no per-instance memory, so it
//! runs on every backend. A T0 plant's modal coordinates are the sum of
//!
//! 1. the **stationary response** of its lowest `K_0 ≤ 4` modes to the field's turbulence: the
//!    mean drag's static deflection plus a spectral synthesis over [`T0_FREQUENCIES`] fixed
//!    frequencies per mode, amplitudes from `|H_k(ω_j)|² S_u(ω_j)` (Kaimal-shaped `S_u`, the
//!    drag linearized about the mean), phases from the plant's position;
//! 2. the **event response** to the events of its 64 m region ([`T0EventRing`], at most
//!    [`T0_EVENTS_PER_REGION`]): a gust front's force history (a ramp over its rise, then its
//!    exponential decay) through the closed-form ramp, step and exponential responses of a damped
//!    oscillator; an impulse's ring-down `e^(−ζωt) sin(ω_d t) / ω_d`; a demoted T1 plant's free
//!    decay from its last state (the hand-off).
//!
//! [`t0_modal`] is the CPU mirror of the vertex-stage evaluation (`regia::foliage_dynamics`
//! `t0_*` functions in `shaders/foliage_dynamics_vertex.wgsl`). Original code (spec 141 § 17:
//! Shinya and Fournier, Stam for the stochastic modal response; Craig and Kurdila for the
//! closed forms; ADR-10994).

use std::collections::BTreeMap;

use super::MAX_WIND_SAMPLES;
use super::runtime::SpeciesTable;

/// Modes T0 evaluates at most (`K_0`, spec 141 § 4.5).
pub const T0_MAX_MODES: usize = 4;

/// Synthesis frequencies per mode.
pub const T0_FREQUENCIES: usize = 5;

/// Events a region keeps (spec 141 § 4.5).
pub const T0_EVENTS_PER_REGION: usize = 16;

/// The edge of a T0 event region, metres.
pub const T0_REGION_M: f32 = 64.0;

/// How long an event stays in its ring, seconds (every mode has rung down by then).
pub const T0_EVENT_HORIZON_S: f64 = 60.0;

/// The synthesis frequencies as multiples of the mode's own frequency.
const SYNTH_RATIOS: [f64; T0_FREQUENCIES] = [0.55, 0.8, 1.0, 1.25, 1.7];

/// The Kaimal length scale of the turbulence spectrum, metres.
const KAIMAL_LENGTH_M: f64 = 50.0;

/// The field statistics a T0 plant reads (the coarse level, or the analytic mean on a backend
/// without compute; spec 141 § 5.2).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct T0Statistics {
    /// The mean wind at each sample point, m/s (profile and shelter applied).
    pub sample_mean: [[f32; 3]; MAX_WIND_SAMPLES],
    /// The mean profile factor at each sample point (what a gust front's strength is scaled by).
    pub sample_profile: [f32; MAX_WIND_SAMPLES],
    /// Turbulence intensity `I_u`.
    pub turbulence_intensity: f32,
}

/// One T0 event (spec 141 § 4.5).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum T0Event {
    /// A travelling gust front (the field's [`regia_scene::wind_field::GustFront`] parameters).
    Gust {
        /// The tick the front left its spawn line.
        spawn_tick: u64,
        /// A point on the spawn line, world `[x, z]`.
        origin_m: [f32; 2],
        /// Unit travel direction `[x, z]`.
        direction: [f32; 2],
        /// Travel speed, m/s.
        speed_m_per_s: f32,
        /// Extra wind at the peak on the centre line, m/s.
        strength_m_per_s: f32,
        /// Gaussian lateral standard deviation, m.
        lateral_extent_m: f32,
        /// Leading edge to peak, m.
        rise_m: f32,
        /// Exponential decay length behind the peak, m.
        decay_m: f32,
    },
    /// An impulse at a point (a blast's push, a contact on a full T2 budget), N·s.
    Impulse {
        /// The tick it acts.
        tick: u64,
        /// World position.
        position: [f32; 3],
        /// Plants whose root is within this radius react (linear falloff), metres.
        radius_m: f32,
        /// The impulse, N·s.
        impulse: [f32; 3],
    },
    /// A T1 plant demoted while ringing: its deviation from T0's response decays freely (spec
    /// 141 § 8.4). [`t0_modal`] adds this free decay on top of the stationary response and the
    /// region's other events, so `q` and `qd` must be the T1 state minus that response at `tick`;
    /// the absolute T1 coordinate would count the mean deflection twice.
    Handoff {
        /// The tick of the state.
        tick: u64,
        /// The plant ([`plant_key`] of its root position).
        plant: u64,
        /// The plant's root, world (the vertex stage matches the plant by it).
        root: [f32; 3],
        /// `q_k` minus T0's response `q_k` at that tick.
        q: [f32; T0_MAX_MODES],
        /// `q̇_k` minus T0's response `q̇_k` at that tick.
        qd: [f32; T0_MAX_MODES],
    },
}

impl T0Event {
    fn tick(&self) -> u64 {
        match *self {
            Self::Gust { spawn_tick, .. } => spawn_tick,
            Self::Impulse { tick, .. } | Self::Handoff { tick, .. } => tick,
        }
    }
}

/// The key of a plant in [`T0Event::Handoff`]: its root position quantized to a millimetre.
pub fn plant_key(root: [f32; 3]) -> u64 {
    let q = |v: f32| (v * 1000.0).round() as i64 as u64;
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for v in [q(root[0]), q(root[1]), q(root[2])] {
        h ^= v;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// The region of world `x`, `z`.
pub fn region_of(x: f32, z: f32) -> (i32, i32) {
    ((x / T0_REGION_M).floor() as i32, (z / T0_REGION_M).floor() as i32)
}

/// The ring of recent events per 64 m region (spec 141 § 4.5).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct T0EventRing {
    regions: BTreeMap<(i32, i32), Vec<T0Event>>,
    /// Events overwritten before their horizon because a region's ring was full.
    pub dropped: u64,
}

impl T0EventRing {
    /// Adds `event` to region `region`, retiring events older than the horizon at `now_tick` (at
    /// `hz` ticks per second) and the oldest when the ring is full.
    pub fn push(&mut self, region: (i32, i32), event: T0Event, now_tick: u64, hz: f32) {
        let horizon = (T0_EVENT_HORIZON_S * f64::from(hz.max(1.0))) as u64;
        let ring = self.regions.entry(region).or_default();
        ring.retain(|e| now_tick.saturating_sub(e.tick()) <= horizon);
        if ring.len() >= T0_EVENTS_PER_REGION {
            ring.remove(0);
            self.dropped += 1;
        }
        ring.push(event);
    }

    /// Adds a local event at world `x`, `z` to its own region.
    pub fn push_at(&mut self, x: f32, z: f32, event: T0Event, now_tick: u64, hz: f32) {
        self.push(region_of(x, z), event, now_tick, hz);
    }

    /// Adds a gust front to every region whose centre is within `radius_m` of `center` (the T0
    /// window around the camera).
    pub fn push_gust(&mut self, gust: T0Event, center: [f32; 2], radius_m: f32, now_tick: u64, hz: f32) {
        let r = (radius_m / T0_REGION_M).ceil() as i32;
        let (cx, cz) = region_of(center[0], center[1]);
        for dz in -r..=r {
            for dx in -r..=r {
                self.push((cx + dx, cz + dz), gust, now_tick, hz);
            }
        }
    }

    /// The events of the region holding world `x`, `z`.
    pub fn events_at(&self, x: f32, z: f32) -> &[T0Event] {
        self.regions.get(&region_of(x, z)).map_or(&[], Vec::as_slice)
    }

    /// Regions holding events.
    pub fn region_count(&self) -> usize {
        self.regions.len()
    }
}

/// `(1 - exp(-x)) / x` for `x >= 0`, exact at `x = 0` and finite for all `x >= 0`.
fn phi1(x: f64) -> f64 {
    if x == 0.0 { 1.0 } else { -(-x).exp_m1() / x }
}

/// `(x - 1 + exp(-x)) / x²` for `x >= 0`, exact at `x = 0` (`1/2`) and finite for all `x >= 0`.
fn psi2(x: f64) -> f64 {
    if x < 1e-2 {
        0.5 - x * (1.0 / 6.0 - x * (1.0 / 24.0 - x * (1.0 / 120.0 - x * (1.0 / 720.0 - x / 5040.0))))
    } else {
        (1.0 + (-x).exp_m1() / x) / x
    }
}

/// `(1 - (1 + x) exp(-x)) / x²` for `x >= 0`, exact at `x = 0` (`1/2`) and finite for all `x >= 0`.
fn psi2_alt(x: f64) -> f64 {
    if x < 1e-2 {
        0.5 - x
            * (1.0 / 3.0
                - x * (1.0 / 8.0 - x * (1.0 / 30.0 - x * (1.0 / 144.0 - x * (1.0 / 840.0 - x / 5760.0)))))
    } else {
        (-(-x).exp_m1() / x - (-x).exp()) / x
    }
}

/// A damped oscillator `q̈ + 2ζω q̇ + ω² q = f` (under-, critically and over-damped), with its
/// closed-form unit responses.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Oscillator {
    /// Angular frequency, rad/s.
    pub omega: f64,
    /// Damping ratio (`>= 0`).
    pub zeta: f64,
}

impl Oscillator {
    /// An oscillator with angular frequency `omega` (rad/s) and damping ratio `zeta` (`>= 0`,
    /// supporting under-, critically and over-damped modes).
    pub fn new(omega: f64, zeta: f64) -> Self {
        Self {
            omega: if omega.is_finite() { omega.max(1e-6) } else { 1e-6 },
            zeta: if zeta.is_finite() { zeta.max(0.0) } else { 0.0 },
        }
    }

    /// Homogeneous solutions `(C(t), S(t))` with `C(0) = 1, C'(0) = 0` and `S(0) = 0, S'(0) = 1`,
    /// using stable negative real-root exponentials when `zeta > 1`.
    fn cs(&self, t: f64) -> (f64, f64) {
        let (w, z) = (self.omega, self.zeta);
        let wz = z * w;
        let disc = 1.0 - z * z;
        if disc > 1e-9 {
            let wd = w * disc.sqrt();
            let e = (-wz * t).exp();
            let (sin_t, cos_t) = (wd * t).sin_cos();
            let s = e * (sin_t / wd);
            let c = e * cos_t + wz * s;
            (c, s)
        } else if disc < -1e-9 {
            let rt = (-disc).sqrt();
            let wd = w * rt;
            let r1 = -w / (z + rt);
            let e1 = (r1 * t).exp();
            let s = t * e1 * phi1(2.0 * wd * t);
            let c = e1 - r1 * s;
            (c, s)
        } else {
            let e = (-wz * t).exp();
            let s = t * e;
            let c = e * (1.0 + wz * t);
            (c, s)
        }
    }

    /// Response to a unit step of force from `t = 0` (zero before).
    pub fn step(&self, t: f64) -> f64 {
        if t <= 0.0 {
            return 0.0;
        }
        let (c, _) = self.cs(t);
        (1.0 - c) / (self.omega * self.omega)
    }

    /// Response to a unit impulse at `t = 0`.
    pub fn impulse(&self, t: f64) -> f64 {
        if t <= 0.0 {
            return 0.0;
        }
        self.cs(t).1
    }

    /// Response to the force `f(t) = t` from `t = 0`.
    pub fn ramp(&self, t: f64) -> f64 {
        if t <= 0.0 {
            return 0.0;
        }
        let (w, z) = (self.omega, self.zeta);
        let (c, s) = self.cs(t);
        (t - 2.0 * z / w * (1.0 - c) - s) / (w * w)
    }

    /// Response to the force `f(t) = e^(−λt)` from `t = 0`.
    pub fn exponential(&self, t: f64, lambda: f64) -> f64 {
        if t <= 0.0 {
            return 0.0;
        }
        let (w, z) = (self.omega, self.zeta);
        let disc = 1.0 - z * z;
        if disc > 1e-9 {
            let (c, s) = self.cs(t);
            let denom = w * w - 2.0 * z * w * lambda + lambda * lambda;
            ((-lambda * t).exp() - c + lambda * s) / denom
        } else if disc < -1e-9 {
            let rt = (-disc).sqrt();
            let wd = w * rt;
            let a1 = w / (z + rt);
            let a2 = w * (z + rt);
            let i1 = t * (-a1.min(lambda) * t).exp() * phi1((a1 - lambda).abs() * t);
            let i2 = t * (-a2.min(lambda) * t).exp() * phi1((a2 - lambda).abs() * t);
            (i1 - i2) / (2.0 * wd)
        } else {
            let wz = z * w;
            if lambda >= wz {
                t * t * (-wz * t).exp() * psi2((lambda - wz) * t)
            } else {
                t * t * (-lambda * t).exp() * psi2_alt((wz - lambda) * t)
            }
        }
    }

    /// Free response from `q0`, `qd0` at `t = 0`.
    pub fn free(&self, t: f64, q0: f64, qd0: f64) -> f64 {
        if t < 0.0 {
            return 0.0;
        }
        let (c, s) = self.cs(t);
        q0 * c + qd0 * s
    }

    /// Response to a gust front's force history: a ramp from 0 to 1 over `rise_s`, then
    /// `e^(−(t − rise_s) / decay_s)`.
    pub fn gust(&self, t: f64, rise_s: f64, decay_s: f64) -> f64 {
        if t <= 0.0 {
            return 0.0;
        }
        let tr = rise_s.max(1e-3);
        let lambda = 1.0 / decay_s.max(1e-3);
        let ramp = (self.ramp(t) - self.ramp(t - tr)) / tr;
        let tail = if t > tr {
            self.exponential(t - tr, lambda) - self.step(t - tr)
        } else {
            0.0
        };
        ramp + tail
    }

    /// `|H(ω_j)|` for the transfer function `1 / (ω² − ω_j² + 2iζωω_j)`.
    pub fn gain(&self, omega_j: f64) -> f64 {
        let w = self.omega;
        let re = w * w - omega_j * omega_j;
        let im = 2.0 * self.zeta * w * omega_j;
        1.0 / (re * re + im * im).sqrt()
    }
}

/// A plant's drag at relative velocity `u` for sample `s` (the T1 rule).
fn drag(sp: &SpeciesTable, s: usize, u: [f32; 3]) -> [f64; 3] {
    let u = u.map(f64::from);
    let mag = (u[0] * u[0] + u[1] * u[1] + u[2] * u[2]).sqrt();
    if mag <= 0.0 {
        return [0.0; 3];
    }
    let g = f64::from(sp.sample_drag[s]) * mag.powf(1.0 + f64::from(sp.reconfiguration));
    u.map(|c| g * c)
}

/// The 32-bit seed of a plant's synthesis phases: its root quantized to a millimetre, hashed with
/// `lowbias32` (the vertex stage computes the same: `t0_seed` in `shaders/foliage_t0.wgsl`).
pub fn t0_seed(root: [f32; 3]) -> u32 {
    use regia_scene::wind_field::lowbias32;
    let q = |v: f32| ((v * 1000.0 + 0.5).floor() as i32) as u32;
    lowbias32(q(root[0]) ^ lowbias32(q(root[1]) ^ lowbias32(q(root[2]))))
}

/// The synthesis phase of mode `k`, frequency `j` for a plant of seed `seed`, radians.
pub fn t0_phase(seed: u32, k: usize, j: usize) -> f64 {
    let h = regia_scene::wind_field::lowbias32(
        seed ^ ((k * T0_FREQUENCIES + j) as u32).wrapping_mul(0x9e37_79b9),
    );
    std::f64::consts::TAU * (f64::from(h) / 4_294_967_296.0)
}

/// The generalized force of a gust front on each T0 mode at its peak on the front's centre line:
/// the drag at the mean plus the gust (scaled by each sample's profile) minus the drag at the
/// mean. A plant off the centre line takes it times the lateral Gaussian.
pub fn t0_gust_forces(
    sp: &SpeciesTable,
    stats: &T0Statistics,
    direction: [f32; 2],
    strength: f32,
) -> [f64; T0_MAX_MODES] {
    let mut out = [0.0; T0_MAX_MODES];
    let (ux, uz) = (f64::from(direction[0]), f64::from(direction[1]));
    let amp = f64::from(strength);
    for (k, o) in out.iter_mut().enumerate().take(sp.modes.min(T0_MAX_MODES)) {
        for s in 0..sp.samples {
            let w = sp.wind_projections[k * sp.samples + s].map(f64::from);
            let u0 = stats.sample_mean[s];
            let pk = f64::from(stats.sample_profile[s]);
            let gust = [
                u0[0] + (ux * amp * pk) as f32,
                u0[1],
                u0[2] + (uz * amp * pk) as f32,
            ];
            let f1 = drag(sp, s, gust);
            let f0 = drag(sp, s, u0);
            *o += w[0] * (f1[0] - f0[0]) + w[1] * (f1[1] - f0[1]) + w[2] * (f1[2] - f0[2]);
        }
    }
    out
}

/// The per-mode response parameters of a T0 plant under `stats`: the oscillator with its
/// aerodynamic damping, the static deflection and the synthesis amplitudes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct T0Mode {
    /// The oscillator (structural plus aerodynamic damping).
    pub osc: Oscillator,
    /// Static deflection of the mean drag.
    pub mean_q: f64,
    /// Synthesis angular frequencies.
    pub omega_j: [f64; T0_FREQUENCIES],
    /// Synthesis amplitudes.
    pub amp_j: [f64; T0_FREQUENCIES],
}

/// The T0 modes of species `sp` under `stats` (the lowest `min(K, 4)`).
pub fn t0_modes(sp: &SpeciesTable, stats: &T0Statistics) -> Vec<T0Mode> {
    let k0 = sp.modes.min(T0_MAX_MODES);
    let beta = f64::from(sp.reconfiguration);
    (0..k0)
        .map(|k| {
            let omega = f64::from(sp.omega[k]);
            let mut mean_f = 0.0f64;
            let mut c_aero = 0.0f64;
            let mut gain_u = 0.0f64;
            let mut speed_ref = 0.0f64;
            for s in 0..sp.samples {
                let w = sp.wind_projections[k * sp.samples + s].map(f64::from);
                let u = stats.sample_mean[s].map(f64::from);
                let f = drag(sp, s, stats.sample_mean[s]);
                mean_f += w[0] * f[0] + w[1] * f[1] + w[2] * f[2];
                let mag = (u[0] * u[0] + u[1] * u[1] + u[2] * u[2]).sqrt();
                speed_ref = speed_ref.max(mag);
                if mag > 0.0 {
                    let e = u.map(|c| c / mag);
                    let along = w[0] * e[0] + w[1] * e[1] + w[2] * e[2];
                    let ww = w[0] * w[0] + w[1] * w[1] + w[2] * w[2];
                    let d = f64::from(sp.sample_drag[s]) * mag.powf(1.0 + beta);
                    // Linearized drag: d = g in F = g u, so ∂F/∂u has (2 + β) along the wind and
                    // 1 across it.
                    c_aero += d * ((2.0 + beta) * along * along + (ww - along * along));
                    gain_u += (2.0 + beta) * d * along;
                }
            }
            let zeta = f64::from(sp.zeta[k]) + c_aero / (2.0 * omega);
            let osc = Oscillator::new(omega, zeta);
            let sigma = f64::from(stats.turbulence_intensity) * speed_ref;
            let mut omega_j = [0.0; T0_FREQUENCIES];
            let mut amp_j = [0.0; T0_FREQUENCIES];
            for j in 0..T0_FREQUENCIES {
                let wj = omega * SYNTH_RATIOS[j];
                let lo = if j == 0 {
                    0.4
                } else {
                    0.5 * (SYNTH_RATIOS[j - 1] + SYNTH_RATIOS[j])
                };
                let hi = if j + 1 == T0_FREQUENCIES {
                    2.2
                } else {
                    0.5 * (SYNTH_RATIOS[j] + SYNTH_RATIOS[j + 1])
                };
                let df = omega * (hi - lo) / std::f64::consts::TAU;
                let f = wj / std::f64::consts::TAU;
                let su = if speed_ref > 0.0 {
                    let l = KAIMAL_LENGTH_M / speed_ref;
                    sigma * sigma * 4.0 * l / (1.0 + 6.0 * f * l).powf(5.0 / 3.0)
                } else {
                    0.0
                };
                omega_j[j] = wj;
                amp_j[j] = (2.0 * su * df).sqrt() * gain_u.abs() * osc.gain(wj);
            }
            T0Mode {
                osc,
                mean_q: mean_f / (omega * omega),
                omega_j,
                amp_j,
            }
        })
        .collect()
}

/// Mean-wind drag forces at each sample point for static-residual bone reconstruction (spec 141
/// § 3.3, § 4.3).
pub(crate) fn t0_mean_forces(sp: &SpeciesTable, stats: &T0Statistics) -> [[f32; 3]; MAX_WIND_SAMPLES] {
    let mut forces = [[0.0f32; 3]; MAX_WIND_SAMPLES];
    for (s, out) in forces
        .iter_mut()
        .enumerate()
        .take(sp.samples.min(MAX_WIND_SAMPLES))
    {
        *out = drag(sp, s, stats.sample_mean[s]).map(|c| c as f32);
    }
    forces
}

/// The T0 modal coordinates of a plant rooted at world `root` at time `t_s` seconds (tick
/// `t_s · hz`): the stationary response plus every event of its region. `modes` comes from
/// [`t0_modes`] for the same `stats`.
pub fn t0_modal(
    sp: &SpeciesTable,
    modes: &[T0Mode],
    stats: &T0Statistics,
    root: [f32; 3],
    events: &[T0Event],
    t_s: f64,
    hz: f32,
) -> [f64; T0_MAX_MODES] {
    let mut q = [0.0f64; T0_MAX_MODES];
    let key = plant_key(root);
    let seed = t0_seed(root);
    let hz = f64::from(hz.max(1.0));
    for (k, m) in modes.iter().enumerate().take(T0_MAX_MODES) {
        let mut v = m.mean_q;
        for j in 0..T0_FREQUENCIES {
            v += m.amp_j[j] * (m.omega_j[j] * t_s + t0_phase(seed, k, j)).cos();
        }
        q[k] = v;
    }
    for e in events {
        match *e {
            T0Event::Gust {
                spawn_tick,
                origin_m,
                direction,
                speed_m_per_s,
                strength_m_per_s,
                lateral_extent_m,
                rise_m,
                decay_m,
            } => {
                let speed = f64::from(speed_m_per_s.max(0.1));
                let dx = f64::from(root[0] - origin_m[0]);
                let dz = f64::from(root[2] - origin_m[1]);
                let (ux, uz) = (f64::from(direction[0]), f64::from(direction[1]));
                let along = dx * ux + dz * uz;
                let across = dx * uz - dz * ux;
                let lat = across / f64::from(lateral_extent_m.max(1.0));
                let lateral = (-0.5 * lat * lat).exp();
                let t_lead = spawn_tick as f64 / hz + along / speed;
                let rise = f64::from(rise_m) / speed;
                let decay = f64::from(decay_m) / speed;
                let df = t0_gust_forces(sp, stats, direction, strength_m_per_s);
                for (k, m) in modes.iter().enumerate().take(T0_MAX_MODES) {
                    q[k] += lateral * df[k] * m.osc.gust(t_s - t_lead, rise, decay);
                }
            }
            T0Event::Impulse {
                tick,
                position,
                radius_m,
                impulse,
            } => {
                let d = [
                    root[0] - position[0],
                    root[1] - position[1],
                    root[2] - position[2],
                ];
                let dist = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt();
                let r = radius_m.max(1e-3);
                if dist > r {
                    continue;
                }
                let weight = f64::from(1.0 - dist / r);
                let top = sp.samples.saturating_sub(1);
                for (k, m) in modes.iter().enumerate().take(T0_MAX_MODES) {
                    let w = sp.wind_projections[k * sp.samples + top];
                    let j = f64::from(w[0] * impulse[0] + w[1] * impulse[1] + w[2] * impulse[2]);
                    q[k] += weight * j * m.osc.impulse(t_s - tick as f64 / hz);
                }
            }
            T0Event::Handoff {
                tick,
                plant,
                q: q0,
                qd: qd0,
                ..
            } => {
                if plant != key {
                    continue;
                }
                for (k, m) in modes.iter().enumerate().take(T0_MAX_MODES) {
                    q[k] += m
                        .osc
                        .free(t_s - tick as f64 / hz, f64::from(q0[k]), f64::from(qd0[k]));
                }
            }
        }
    }
    q
}

/// Uniform of the `t0_eval` compute entry of `foliage_t0.wgsl` (`T0Counts`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct T0Counts {
    /// Queries, modes, events, 0.
    n: [u32; 4],
}

/// Rust and WGSL struct rows of the T0 query entry (`shader_contract`, ADR-3002).
pub(crate) fn contract_rows() -> Vec<crate::ContractRow> {
    vec![crate::contract_row!(
        "foliage_t0.wgsl",
        "T0Counts",
        T0Counts { n }
    )]
}

/// The `t0_counts` uniform of the `t0_eval` compute entry in `shaders/foliage_t0.wgsl`, as bytes:
/// the query, mode and event counts.
pub fn pack_t0_counts(queries: u32, modes: u32, events: u32) -> Vec<u8> {
    let counts = T0Counts {
        n: [queries, modes, events, 0],
    };
    counts.n.iter().flat_map(|x| x.to_le_bytes()).collect()
}

/// The T0 mode table `shaders/foliage_t0.wgsl` reads: four `vec4` per mode, `[ω, ζ, mean_q, 0]`,
/// `[ω_j 0..3]`, `[ω_j 4, amp_j 0..2]`, `[amp_j 3, amp_j 4, 0, 0]`.
pub fn pack_t0_modes(modes: &[T0Mode]) -> Vec<[f32; 4]> {
    let mut out = Vec::with_capacity(modes.len() * 4);
    for m in modes.iter().take(T0_MAX_MODES) {
        let w = m.omega_j.map(|x| x as f32);
        let a = m.amp_j.map(|x| x as f32);
        out.push([m.osc.omega as f32, m.osc.zeta as f32, m.mean_q as f32, 0.0]);
        out.push([w[0], w[1], w[2], w[3]]);
        out.push([w[4], a[0], a[1], a[2]]);
        out.push([a[3], a[4], 0.0, 0.0]);
    }
    out
}

/// The event table `shaders/foliage_t0.wgsl` reads for species `sp` under `stats`: five `vec4` per
/// event with its per-mode coefficient (a gust's centre-line force, an impulse's `W_top · J`, a
/// hand-off's state) precomputed, times in seconds at `hz` ticks per second.
pub fn pack_t0_events(sp: &SpeciesTable, stats: &T0Statistics, events: &[T0Event], hz: f32) -> Vec<[f32; 4]> {
    let hz = hz.max(1.0);
    let mut out = Vec::with_capacity(events.len() * 5);
    let k0 = sp.modes.min(T0_MAX_MODES);
    for e in events {
        match *e {
            T0Event::Gust {
                spawn_tick,
                origin_m,
                direction,
                speed_m_per_s,
                strength_m_per_s,
                lateral_extent_m,
                rise_m,
                decay_m,
            } => {
                let df = t0_gust_forces(sp, stats, direction, strength_m_per_s);
                out.push([origin_m[0], origin_m[1], direction[0], direction[1]]);
                out.push([speed_m_per_s, lateral_extent_m, rise_m, decay_m]);
                out.push([(spawn_tick as f64 / f64::from(hz)) as f32, 0.0, 0.0, 0.0]);
                out.push(df.map(|x| x as f32));
                out.push([0.0; 4]);
            }
            T0Event::Impulse {
                tick,
                position,
                radius_m,
                impulse,
            } => {
                let top = sp.samples.saturating_sub(1);
                let mut j = [0.0f32; 4];
                for (k, jk) in j.iter_mut().enumerate().take(k0) {
                    let w = sp.wind_projections[k * sp.samples + top];
                    *jk = w[0] * impulse[0] + w[1] * impulse[1] + w[2] * impulse[2];
                }
                out.push([position[0], position[1], position[2], radius_m]);
                out.push([(tick as f64 / f64::from(hz)) as f32, 0.0, 0.0, 0.0]);
                out.push([0.0; 4]);
                out.push(j);
                out.push([1.0, 0.0, 0.0, 0.0]);
            }
            T0Event::Handoff {
                tick, root, q, qd, ..
            } => {
                out.push([root[0], root[1], root[2], 0.0]);
                out.push([(tick as f64 / f64::from(hz)) as f32, 0.0, 0.0, 0.0]);
                out.push(qd);
                out.push(q);
                out.push([2.0, 0.0, 0.0, 0.0]);
            }
        }
    }
    out
}
