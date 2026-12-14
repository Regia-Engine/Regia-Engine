// SPDX-License-Identifier: MPL-2.0
//! The listening demo (ADR-11235 § 5): a creek past a boulder into a cave mouth, rendered offline
//! to stereo WAV twice — **before** (the single-ray occlusion model: one point emitter at the
//! creek, one ray, an obstacle count mapped to gain and low-pass, no room) and **after** (this
//! module set: line source, spectral occlusion with diffraction, room probe with early
//! reflections and reverb) — so the difference can be heard and measured.
//!
//! The renderer is deterministic: the creek is synthesised from seeded noise and bubble chirps
//! (each variation cell has its own seed, so a tap on another cell plays another stretch of
//! creek), the listener walks a fixed path, and acoustics update at 60 Hz exactly as the runtime
//! system does, with parameters interpolated per sample in between (no zipper noise).
//!
//! Synthesis and filters: the bubble model follows the resonant-bubble form in van den Doel,
//! *Physically based models for liquid sounds* (ACM TAP 2, 2005): a damped sinusoid whose pitch
//! rises as the bubble nears the surface. The low-pass is the 2-pole state-variable filter in
//! its trapezoidal form (Zavalishin, *The Art of VA Filter Design*, ch. 4). The reverb is a
//! Schroeder network (Schroeder 1962, *Natural sounding artificial reverberation*, JAES 10): four
//! parallel combs with damped feedback set from the RT60, then two all-passes.

use std::io::Write as _;
use std::path::Path;

use regia_core::math::Vec3;

use super::extended::{ExtendedSource, PreparedSource};
use super::geometry::{AcousticGeometry, AcousticMaterial, AcousticPrimitives, Crossing, OpenFace};
use super::room::{RoomProbe, early_reflections};
use super::spectral::SpectralOcclusion;
use super::{AcousticsTier, reverb_drive};
use crate::occlusion::OcclusionTuning;

/// The demo's sample rate.
pub const RENDER_RATE: u32 = 48_000;

/// Acoustics update rate (the runtime's frame rate), Hz.
const CONTROL_HZ: f32 = 60.0;

/// Which model renders.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenderMode {
    /// The single-ray model: a point emitter, one ray, obstacle count → gain and low-pass, no room.
    Before,
    /// Line source, spectral occlusion with diffraction, room probe, early reflections, reverb.
    After,
}

impl RenderMode {
    /// `before` or `after`.
    pub fn name(self) -> &'static str {
        match self {
            Self::Before => "before",
            Self::After => "after",
        }
    }
}

/// A listener walk: piecewise linear through `points` over `seconds`, at constant speed.
#[derive(Clone, Debug, PartialEq)]
pub struct ListenerPath {
    /// Waypoints, world space (at ear height).
    pub points: Vec<Vec3>,
    /// Duration of the walk, seconds.
    pub seconds: f32,
}

impl ListenerPath {
    fn length(&self) -> f32 {
        self.points.windows(2).map(|w| w[0].distance(w[1])).sum()
    }

    /// Position and walking direction at time `t` seconds.
    pub fn at(&self, t: f32) -> (Vec3, Vec3) {
        let total = self.length();
        if self.points.len() < 2 || total <= 0.0 {
            return (self.points.first().copied().unwrap_or(Vec3::ZERO), Vec3::NEG_Z);
        }
        let mut s = (t / self.seconds.max(1e-3)).clamp(0.0, 1.0) * total;
        for w in self.points.windows(2) {
            let len = w[0].distance(w[1]);
            if s <= len || len <= 0.0 {
                let dir = (w[1] - w[0]).normalize_or(Vec3::NEG_Z);
                return (w[0].lerp(w[1], if len > 0.0 { s / len } else { 0.0 }), dir);
            }
            s -= len;
        }
        let n = self.points.len();
        let dir = (self.points[n - 1] - self.points[n - 2]).normalize_or(Vec3::NEG_Z);
        (self.points[n - 1], dir)
    }
}

/// One demo scenario.
#[derive(Clone, Debug)]
pub struct CreekScenario {
    /// Name (file stem).
    pub name: &'static str,
    /// What the scenario shows.
    pub description: &'static str,
    /// The creek (or another extended source).
    pub creek: ExtendedSource,
    /// A point source instead of the creek (the bird); `None` plays the creek.
    pub point_source: Option<Vec3>,
    /// The world.
    pub geometry: AcousticPrimitives,
    /// The listener's walk.
    pub path: ListenerPath,
    /// The tier the "after" render uses.
    pub tier: AcousticsTier,
    /// Synthesis seed.
    pub seed: u64,
}

fn creek_line() -> ExtendedSource {
    // A gently meandering creek along x at z ≈ 0, 60 m long.
    ExtendedSource::line((0..=30).map(|i| {
        let x = -30.0 + 2.0 * i as f32;
        Vec3::new(x, 0.2, 0.8 * (x * 0.15).sin())
    }))
    .seeded(0xC4EE_C001)
}

fn valley() -> AcousticPrimitives {
    AcousticPrimitives::new().with_ground(0.0, AcousticMaterial::Earth)
}

impl CreekScenario {
    /// The combined demo: walk along the bank, pass behind a boulder, climb to a cave mouth that
    /// faces the creek and walk deep inside.
    pub fn demo() -> Self {
        Self {
            name: "creek_boulder_cave",
            description: "along the creek bank, behind a boulder, into a cave mouth and deep inside",
            creek: creek_line(),
            point_source: None,
            geometry: valley()
                .with_sphere(Vec3::new(-2.0, 1.4, 3.8), 2.0, AcousticMaterial::Rock)
                .with_cave(
                    Vec3::new(8.0, 2.0, 22.0),
                    Vec3::new(3.0, 2.0, 8.0),
                    3.0,
                    AcousticMaterial::WetRock,
                    OpenFace::NegZ,
                ),
            path: ListenerPath {
                points: vec![
                    Vec3::new(-14.0, 1.7, 6.2),
                    Vec3::new(2.0, 1.7, 6.2),
                    Vec3::new(8.0, 1.7, 11.0),
                    Vec3::new(8.0, 1.7, 27.0),
                ],
                seconds: 24.0,
            },
            tier: AcousticsTier::Desktop,
            seed: 27,
        }
    }

    /// Behind the boulder only: the creek dulls and thins, then returns.
    pub fn boulder() -> Self {
        Self {
            name: "boulder",
            description: "walking past a 4 m boulder between the listener and the creek",
            path: ListenerPath {
                points: vec![Vec3::new(-10.0, 1.7, 6.2), Vec3::new(6.0, 1.7, 6.2)],
                seconds: 10.0,
            },
            ..Self::demo()
        }
    }

    /// From the open bank into the cave and to its back wall.
    pub fn cave() -> Self {
        Self {
            name: "cave",
            description: "from the bank through the cave mouth to the back of the cave",
            path: ListenerPath {
                points: vec![Vec3::new(8.0, 1.7, 6.0), Vec3::new(8.0, 1.7, 28.0)],
                seconds: 12.0,
            },
            ..Self::demo()
        }
    }

    /// Along the creek for 50 m: a line, not one looping point.
    pub fn along_creek() -> Self {
        Self {
            name: "along_creek",
            description: "walking 50 m along the bank, 3 m from the water",
            geometry: valley(),
            path: ListenerPath {
                points: vec![Vec3::new(-25.0, 1.7, 3.0), Vec3::new(25.0, 1.7, 3.0)],
                seconds: 12.0,
            },
            ..Self::demo()
        }
    }

    /// A bird in a tree crown: the leaves take a little off the top, the trunk shadows it.
    pub fn bird_in_tree() -> Self {
        Self {
            name: "bird_in_tree",
            description: "circling a tree with a bird inside its crown (foliage and a wooden trunk)",
            point_source: Some(Vec3::new(0.0, 6.0, 0.0)),
            geometry: valley()
                .with_sphere(Vec3::new(0.0, 6.5, 0.0), 3.0, AcousticMaterial::Foliage)
                .with_box(
                    Vec3::new(0.0, 2.5, 0.0),
                    Vec3::new(0.3, 2.5, 0.3),
                    AcousticMaterial::Wood,
                ),
            path: ListenerPath {
                points: (0..=16)
                    .map(|i| {
                        let a = i as f32 / 16.0 * std::f32::consts::TAU;
                        Vec3::new(8.0 * a.cos(), 1.7, 8.0 * a.sin())
                    })
                    .collect(),
                seconds: 12.0,
            },
            ..Self::demo()
        }
    }

    /// Every scenario of the demo.
    pub fn all() -> Vec<Self> {
        vec![
            Self::demo(),
            Self::boulder(),
            Self::cave(),
            Self::along_creek(),
            Self::bird_in_tree(),
        ]
    }

    /// The same scenario cut to its first `seconds` (tests render short versions).
    #[must_use]
    pub fn shortened(mut self, seconds: f32) -> Self {
        let full = self.path.seconds;
        if seconds < full {
            let (end, _) = self.path.at(seconds);
            let total = self.path.length();
            let mut keep = vec![self.path.points[0]];
            let mut walked = 0.0;
            let target = total * seconds / full;
            for w in self.path.points.windows(2) {
                let len = w[0].distance(w[1]);
                if walked + len >= target {
                    break;
                }
                walked += len;
                keep.push(w[1]);
            }
            keep.push(end);
            self.path = ListenerPath {
                points: keep,
                seconds,
            };
        }
        self
    }
}

/// Measurements of a render.
#[derive(Clone, Debug, PartialEq)]
pub struct ScenarioMetrics {
    /// Whole-render level, dBFS RMS.
    pub rms_db: f32,
    /// Level per second of the render, dBFS RMS.
    pub second_rms_db: Vec<f32>,
    /// Energy above ~3 kHz over energy below ~500 Hz per second, dB (brightness).
    pub second_brightness_db: Vec<f32>,
    /// The same brightness of the dry (direct) path alone, before early reflections and reverb:
    /// what occlusion does, without the ground reflection's comb filter.
    pub second_dry_brightness_db: Vec<f32>,
    /// Largest change of the dry gain between two consecutive samples, dB (zipper check).
    pub max_gain_step_db: f32,
    /// Largest change of the low-pass cutoff between two consecutive samples, octaves.
    pub max_cutoff_step_oct: f32,
    /// Reverberant-tail energy over dry energy per second, dB (−100 with no reverb); early
    /// reflections are not counted.
    pub second_wet_db: Vec<f32>,
    /// Largest sample magnitude.
    pub peak: f32,
}

/// A rendered scenario.
#[derive(Clone, Debug)]
pub struct RenderedScenario {
    /// Left channel at [`RENDER_RATE`].
    pub left: Vec<f32>,
    /// Right channel.
    pub right: Vec<f32>,
    /// What it measured.
    pub metrics: ScenarioMetrics,
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> f32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        ((self.0 >> 40) as f32 / (1u64 << 24) as f32) * 2.0 - 1.0
    }
    fn unit(&mut self) -> f32 {
        self.next() * 0.5 + 0.5
    }
}

#[derive(Clone, Copy, Default)]
struct Bubble {
    phase: f32,
    freq: f32,
    rise: f32,
    amp: f32,
    decay: f32,
}

/// One creek voice: a noise bed and resonant bubbles, seeded per variation cell.
struct CreekVoice {
    rng: Rng,
    bubbles: [Bubble; 24],
    hp: f32,
    lp: f32,
    prev: f32,
    rate_per_s: f32,
}

impl ControlState {
    fn cell(&self, cell: i64) -> Option<(f32, f32)> {
        self.taps[..self.tap_count]
            .iter()
            .find(|t| t.0 == cell)
            .map(|t| (t.1, t.2))
    }
}

impl CreekVoice {
    fn new(seed: u64) -> Self {
        Self {
            rng: Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1),
            bubbles: [Bubble::default(); 24],
            hp: 0.0,
            lp: 0.0,
            prev: 0.0,
            rate_per_s: 40.0,
        }
    }

    fn sample(&mut self, rate: f32) -> f32 {
        let white = self.rng.next();
        // Bed: band-limited noise, ~300 Hz – 5 kHz.
        self.lp += (white - self.lp) * 0.45;
        let hp_in = self.lp;
        self.hp = 0.96 * (self.hp + hp_in - self.prev);
        self.prev = hp_in;
        let mut out = self.hp * 0.12;
        if self.rng.unit() < self.rate_per_s / rate
            && let Some(slot) = self.bubbles.iter_mut().find(|b| b.amp < 1e-4)
        {
            let f = 500.0 + 1800.0 * self.rng.unit().powi(2);
            *slot = Bubble {
                phase: 0.0,
                freq: f,
                rise: 1.0 + (0.5 + self.rng.unit()) * 8.0 / rate,
                amp: 0.05 + 0.15 * self.rng.unit(),
                decay: (-1.0 / ((0.004 + 0.012 * self.rng.unit()) * rate)).exp(),
            };
        }
        for b in &mut self.bubbles {
            if b.amp < 1e-4 {
                continue;
            }
            out += b.amp * (b.phase * std::f32::consts::TAU).sin();
            b.phase = (b.phase + b.freq / rate).fract();
            b.freq = (b.freq * b.rise).min(8000.0);
            b.amp *= b.decay;
        }
        out
    }
}

/// A bird: short seeded chirps (rising sweeps around 3–5 kHz) in phrases.
struct BirdVoice {
    rng: Rng,
    t: f32,
    next_phrase: f32,
    chirp: Option<(f32, f32, f32)>,
    left_in_phrase: u32,
    phase: f32,
}

impl BirdVoice {
    fn new(seed: u64) -> Self {
        Self {
            rng: Rng(seed | 1),
            t: 0.0,
            next_phrase: 0.2,
            chirp: None,
            left_in_phrase: 0,
            phase: 0.0,
        }
    }
    fn sample(&mut self, rate: f32) -> f32 {
        self.t += 1.0 / rate;
        if self.chirp.is_none() && self.t >= self.next_phrase {
            if self.left_in_phrase == 0 {
                self.left_in_phrase = 3 + (self.rng.unit() * 4.0) as u32;
            }
            let f0 = 2800.0 + 1500.0 * self.rng.unit();
            self.chirp = Some((self.t, f0, 0.06 + 0.05 * self.rng.unit()));
        }
        let mut out = 0.0;
        if let Some((start, f0, len)) = self.chirp {
            let x = (self.t - start) / len;
            if x >= 1.0 {
                self.chirp = None;
                self.left_in_phrase = self.left_in_phrase.saturating_sub(1);
                self.next_phrase = self.t
                    + if self.left_in_phrase == 0 {
                        0.8 + self.rng.unit()
                    } else {
                        0.05
                    };
            } else {
                let f = f0 * (1.0 + 0.4 * x);
                self.phase = (self.phase + f / rate).fract();
                let env = (x * std::f32::consts::PI).sin();
                out = 0.3 * env * (self.phase * std::f32::consts::TAU).sin();
            }
        }
        out
    }
}

/// Trapezoidal 2-pole state-variable low-pass (unit DC gain).
#[derive(Default, Clone, Copy)]
struct Svf {
    ic1: f32,
    ic2: f32,
}

impl Svf {
    fn lowpass(&mut self, x: f32, cutoff: f32, rate: f32) -> f32 {
        let g = (std::f32::consts::PI * (cutoff / rate).min(0.49)).tan();
        let k = std::f32::consts::SQRT_2; // Butterworth damping
        let a1 = 1.0 / (1.0 + g * (g + k));
        let a2 = g * a1;
        let a3 = g * a2;
        let v3 = x - self.ic2;
        let v1 = a1 * self.ic1 + a2 * v3;
        let v2 = self.ic2 + a2 * self.ic1 + a3 * v3;
        self.ic1 = 2.0 * v1 - self.ic1;
        self.ic2 = 2.0 * v2 - self.ic2;
        v2
    }
}

/// A Schroeder reverb per channel: four damped combs and two all-passes.
struct Reverb {
    combs: Vec<(Vec<f32>, usize, f32)>,
    allpasses: Vec<(Vec<f32>, usize)>,
}

impl Reverb {
    fn new(rate: f32, spread: usize) -> Self {
        let comb_ms = [29.7, 37.1, 41.1, 43.7];
        let ap_ms = [5.0, 1.7];
        Self {
            combs: comb_ms
                .iter()
                .map(|ms| (vec![0.0; (ms * 0.001 * rate) as usize + spread], 0, 0.0))
                .collect(),
            allpasses: ap_ms
                .iter()
                .map(|ms| (vec![0.0; (ms * 0.001 * rate) as usize + spread / 2], 0))
                .collect(),
        }
    }

    fn process(&mut self, x: f32, rt60: f32, damping: f32, rate: f32) -> f32 {
        let mut sum = 0.0;
        for (buf, pos, lp) in &mut self.combs {
            let len = buf.len();
            let y = buf[*pos];
            let g = 10f32.powf(-3.0 * len as f32 / rate / rt60.max(0.05)).min(0.98);
            *lp = y * (1.0 - damping) + *lp * damping;
            buf[*pos] = x + *lp * g;
            *pos = (*pos + 1) % len;
            sum += y;
        }
        let mut y = sum * 0.25;
        for (buf, pos) in &mut self.allpasses {
            let len = buf.len();
            let d = buf[*pos];
            let v = y + 0.5 * d;
            buf[*pos] = v;
            y = d - 0.5 * v;
            *pos = (*pos + 1) % len;
        }
        y
    }
}

/// Up to this many early-reflection taps render.
const ER_TAPS: usize = 6;

#[derive(Clone, Copy, Default)]
struct ControlState {
    /// Per tap: its variation cell, dry gain (amplitude) and pan (−1..1). A cell that appears
    /// fades in from 0 and one that leaves fades out over a control period.
    taps: [(i64, f32, f32); super::extended::MAX_TAPS],
    tap_count: usize,
    cutoff: f32,
    /// Early reflections: delay (samples), gain, pan.
    er: [(f32, f32, f32); ER_TAPS],
    wet: f32,
    rt60: f32,
    damping: f32,
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

fn pan_of(dir: Vec3, forward: Vec3) -> f32 {
    let right = forward.cross(Vec3::Y).normalize_or(Vec3::X);
    dir.normalize_or_zero().dot(right).clamp(-1.0, 1.0)
}

fn equal_power(pan: f32) -> (f32, f32) {
    let a = (pan.clamp(-1.0, 1.0) + 1.0) * std::f32::consts::FRAC_PI_4;
    (a.cos(), a.sin())
}

fn db(x: f32) -> f32 {
    10.0 * x.max(1e-12).log10()
}

/// Renders `scenario` with `mode` at [`RENDER_RATE`].
pub fn render_scenario(scenario: &CreekScenario, mode: RenderMode) -> RenderedScenario {
    let _span = tracing::debug_span!("acoustics_render_scenario").entered();
    let rate = RENDER_RATE as f32;
    let frames = (scenario.path.seconds * rate) as usize;
    let control_every = (rate / CONTROL_HZ) as usize;
    let geom: &dyn AcousticGeometry = &scenario.geometry;
    let budget = scenario.tier.budget();
    let prepared: Option<PreparedSource> = scenario.creek.prepare();
    let taps = if mode == RenderMode::After {
        budget.extended_taps.clamp(1, super::extended::MAX_TAPS)
    } else {
        1
    };
    let mut voices: Vec<(i64, CreekVoice)> = Vec::new();
    let mut bird = BirdVoice::new(scenario.seed);
    let mut occ = SpectralOcclusion::new();
    let occ_settings = budget.occlusion;
    let tuning = OcclusionTuning::default();
    let mut before_amount = 0.0f32;
    let mut room = RoomProbe::new(budget.room);
    let mut svf_l = Svf::default();
    let mut svf_r = Svf::default();
    let mut reverb_l = Reverb::new(rate, 0);
    let mut reverb_r = Reverb::new(rate, 23);
    let er_len = (0.12 * rate) as usize;
    let mut er_buf = vec![0.0f32; er_len];
    let mut er_pos = 0usize;
    let mut prev = ControlState {
        cutoff: 20_000.0,
        rt60: 0.3,
        ..Default::default()
    };
    let mut next = prev;
    let mut left = Vec::with_capacity(frames);
    let mut right = Vec::with_capacity(frames);
    let mut dry_energy = vec![0.0f64; scenario.path.seconds.ceil() as usize + 1];
    let mut dry_mono: Vec<f32> = Vec::with_capacity(frames);
    let mut wet_energy = dry_energy.clone();
    let mut max_gain_step_db = 0.0f32;
    let mut max_cutoff_step_oct = 0.0f32;
    let mut last_gain_db: Option<f32> = None;
    let mut last_cutoff: Option<f32> = None;
    let mut scratch: Vec<Crossing> = Vec::new();
    let mut cells: Vec<i64> = Vec::new();
    let dt = 1.0 / CONTROL_HZ;
    for n in 0..frames {
        if n % control_every == 0 {
            prev = next;
            let t = n as f32 / rate;
            let (listener, forward) = scenario.path.at(t);
            next = ControlState {
                cutoff: 20_000.0,
                rt60: prev.rt60,
                damping: prev.damping,
                ..Default::default()
            };
            // Source placement.
            let mut tap_points: Vec<(Vec3, f32, f32, i64)> = Vec::new(); // pos, weight, gain db, cell
            match (scenario.point_source, &prepared, mode) {
                (Some(p), _, _) => tap_points.push((p, 1.0, 0.0, 0)),
                (None, Some(src), RenderMode::After) => {
                    let h = src.hear(listener, 200.0);
                    for tap in h.taps.iter().take(taps) {
                        tap_points.push((tap.position, tap.weight, h.gain_db + tap.variation_db, tap.cell));
                    }
                }
                (None, Some(src), RenderMode::Before) => {
                    // One point emitter where a designer would drop it: the creek's middle.
                    let mid = src.hear(Vec3::new(0.0, 50.0, 0.0), 1e6).nearest;
                    tap_points.push((mid, 1.0, 0.0, 0));
                }
                (None, None, _) => {}
            }
            let nearest = tap_points.first().map_or(Vec3::ZERO, |t| t.0);
            // Occlusion.
            let (occ_gain_db, cutoff) = match mode {
                RenderMode::After => {
                    // A line samples itself at equal-energy points (the runtime system does the same).
                    let fan_targets = prepared
                        .as_ref()
                        .filter(|_| scenario.point_source.is_none())
                        .map_or_else(Vec::new, |s| {
                            s.occlusion_targets(listener, occ_settings.rays_per_emitter)
                        });
                    let mut q = budget.queries_per_frame;
                    occ.step_toward(geom, listener, nearest, &fan_targets, &occ_settings, &mut q);
                    let settings = occ_settings;
                    occ.smooth(dt, &settings);
                    let loss = occ.smoothed_loss();
                    (loss.gain_db(), loss.cutoff_hz())
                }
                RenderMode::Before => {
                    scratch.clear();
                    geom.segment(listener, nearest, &mut scratch);
                    // The physics provider counts bodies; the ground is not a body.
                    let bodies = scratch
                        .iter()
                        .filter(|c| c.material != AcousticMaterial::Earth)
                        .count();
                    before_amount = tuning.smooth(before_amount, tuning.amount_for_obstacles(bodies), dt);
                    (
                        crate::spatial::gain_to_db(tuning.gain(before_amount)),
                        tuning.cutoff_hz(before_amount) as f32,
                    )
                }
            };
            next.cutoff = cutoff;
            // The line gain is relative to a point at the nearest distance: every tap shares that
            // distance's attenuation and the taps split the energy by weight.
            let near_d = nearest.distance(listener).max(1.0);
            for (pos, weight, gain_db, cell) in &tap_points {
                if next.tap_count == next.taps.len() || next.cell(*cell).is_some() {
                    continue;
                }
                let g = weight.sqrt() / near_d * 10f32.powf((gain_db + occ_gain_db) / 20.0);
                next.taps[next.tap_count] = (*cell, g, pan_of(*pos - listener, forward));
                next.tap_count += 1;
                if voices.iter().all(|(c, _)| c != cell) {
                    let mut voice = CreekVoice::new(scenario.seed ^ (*cell as u64).wrapping_mul(0x2545_F491));
                    // Each stretch of creek babbles at its own rate.
                    voice.rate_per_s = 40.0 * 10f32.powf((gain_db - tap_points[0].2) / 20.0).clamp(0.5, 2.0);
                    voices.push((*cell, voice));
                }
            }
            // Voices of the cells fading in or out this period.
            cells.clear();
            for t in prev.taps[..prev.tap_count]
                .iter()
                .chain(&next.taps[..next.tap_count])
            {
                if !cells.contains(&t.0) {
                    cells.push(t.0);
                }
            }
            voices.retain(|(c, _)| cells.contains(c));
            // Room.
            if mode == RenderMode::After && budget.room_enabled {
                let mut rays = budget.room.rays_per_frame;
                let est = room.step(geom, listener, dt, &mut rays).clone();
                let mix = reverb_drive(&est);
                next.wet = mix.weight * 10f32.powf(mix.send_db / 20.0);
                next.rt60 = est.rt60_mid();
                next.damping = est.damping();
                let refl = early_reflections(listener, nearest, &est.planes, Some(geom));
                for (k, r) in refl.iter().take(ER_TAPS).enumerate() {
                    let delay = (r.delay_s * rate).min(er_len as f32 - 2.0);
                    // The taps read the dry signal, which already carries the direct distance gain:
                    // the reflection's level relative to the direct sound applies as it is.
                    let g = 10f32.powf(r.gain_db[1] / 20.0);
                    next.er[k] = (delay, g, pan_of(r.direction, forward));
                }
            }
            if n == 0 {
                prev = next;
            }
        }
        let t = (n % control_every) as f32 / control_every as f32;
        // Dry creek (or bird).
        let mut dl = 0.0;
        let mut dr = 0.0;
        let mut gain_sum = 0.0;
        for &cell in &cells {
            let (g0, p0) = prev
                .cell(cell)
                .unwrap_or((0.0, next.cell(cell).map_or(0.0, |c| c.1)));
            let (g1, p1) = next.cell(cell).unwrap_or((0.0, p0));
            let g = lerp(g0, g1, t);
            // A voice runs while its cell is heard so its waveform stays continuous.
            let s = if scenario.point_source.is_some() {
                bird.sample(rate)
            } else {
                match voices.iter_mut().find(|(c, _)| *c == cell) {
                    Some((_, v)) => v.sample(rate),
                    None => 0.0,
                }
            };
            if g <= 0.0 {
                continue;
            }
            gain_sum += g;
            let (pl, pr) = equal_power(lerp(p0, p1, t));
            dl += s * g * pl;
            dr += s * g * pr;
            if scenario.point_source.is_some() {
                break;
            }
        }
        let cutoff = (prev.cutoff.ln() + (next.cutoff.ln() - prev.cutoff.ln()) * t).exp();
        dl = svf_l.lowpass(dl, cutoff, rate);
        dr = svf_r.lowpass(dr, cutoff, rate);
        // Zipper metrics.
        let gdb = 20.0 * gain_sum.max(1e-9).log10();
        if let Some(p) = last_gain_db {
            max_gain_step_db = max_gain_step_db.max((gdb - p).abs());
        }
        last_gain_db = Some(gdb);
        if let Some(p) = last_cutoff {
            max_cutoff_step_oct = max_cutoff_step_oct.max((cutoff / p).log2().abs());
        }
        last_cutoff = Some(cutoff);
        // Early reflections and reverb.
        let mono = 0.5 * (dl + dr);
        dry_mono.push(mono);
        er_buf[er_pos] = mono;
        let mut wl = 0.0;
        let mut wr = 0.0;
        for (&(d0, g0, p0), &(d1, g1, p1)) in prev.er.iter().zip(&next.er) {
            let g = lerp(g0, g1, t);
            if g <= 0.0 {
                continue;
            }
            let delay = lerp(if g0 > 0.0 { d0 } else { d1 }, d1, t);
            let i = delay.floor();
            let f = delay - i;
            let a = er_buf[(er_pos + er_len - i as usize) % er_len];
            let b = er_buf[(er_pos + er_len - i as usize - 1) % er_len];
            let s = (a * (1.0 - f) + b * f) * g * 1.0;
            let (pl, pr) = equal_power(lerp(p0, p1, t));
            wl += s * pl;
            wr += s * pr;
        }
        er_pos = (er_pos + 1) % er_len;
        let wet = lerp(prev.wet, next.wet, t);
        let rt60 = lerp(prev.rt60, next.rt60, t);
        let damping = lerp(prev.damping, next.damping, t).clamp(0.0, 0.9);
        let rl = reverb_l.process(mono * wet, rt60, damping, rate);
        let rr = reverb_r.process(mono * wet, rt60, damping, rate);
        let out_l = dl + wl + rl;
        let out_r = dr + wr + rr;
        let sec = n / RENDER_RATE as usize;
        dry_energy[sec] += f64::from(dl * dl + dr * dr);
        // The wet metric is the reverberant tail only: the early reflections (the ground's
        // above all) are part of the image everywhere, the tail is what makes a space confined.
        wet_energy[sec] += f64::from(rl * rl + rr * rr);
        left.push(out_l);
        right.push(out_r);
    }
    let metrics = measure(
        &left,
        &right,
        &dry_mono,
        &dry_energy,
        &wet_energy,
        max_gain_step_db,
        max_cutoff_step_oct,
    );
    RenderedScenario { left, right, metrics }
}

/// Energy above ~3 kHz over energy below ~500 Hz, per second of `mono`, dB.
fn brightness_per_second(mono: &[f32]) -> Vec<f32> {
    let rate = RENDER_RATE as f32;
    let mut lo = Svf::default();
    let mut hi_lp = Svf::default();
    mono.chunks(RENDER_RATE as usize)
        .map(|chunk| {
            let (mut e_lo, mut e_hi) = (0.0f64, 0.0f64);
            for &m in chunk {
                let low = lo.lowpass(m, 500.0, rate);
                let high = m - hi_lp.lowpass(m, 3000.0, rate);
                e_lo += f64::from(low * low);
                e_hi += f64::from(high * high);
            }
            db(e_hi as f32) - db(e_lo as f32)
        })
        .collect()
}

fn measure(
    left: &[f32],
    right: &[f32],
    dry_mono: &[f32],
    dry: &[f64],
    wet: &[f64],
    gain_step: f32,
    cutoff_step: f32,
) -> ScenarioMetrics {
    let per = RENDER_RATE as usize;
    let mut second_rms_db = Vec::new();
    let mut total = 0.0f64;
    let mut peak = 0.0f32;
    for (k, chunk) in left.chunks(per).enumerate() {
        let mut e = 0.0f64;
        for (j, l) in chunk.iter().enumerate() {
            let r = right[k * per + j];
            peak = peak.max(l.abs()).max(r.abs());
            e += f64::from(l * l + r * r) * 0.5;
        }
        total += e;
        let n = chunk.len().max(1) as f64;
        second_rms_db.push(db((e / n) as f32));
    }
    let mixed: Vec<f32> = left.iter().zip(right).map(|(l, r)| 0.5 * (l + r)).collect();
    let second_brightness_db = brightness_per_second(&mixed);
    let second_dry_brightness_db = brightness_per_second(dry_mono);
    let second_wet_db = dry
        .iter()
        .zip(wet)
        .take(second_rms_db.len())
        .map(|(d, w)| {
            if *w <= 0.0 {
                -100.0
            } else {
                db(*w as f32) - db(*d as f32)
            }
        })
        .collect();
    ScenarioMetrics {
        rms_db: db((total / left.len().max(1) as f64) as f32),
        second_rms_db,
        second_brightness_db,
        second_dry_brightness_db,
        max_gain_step_db: gain_step,
        max_cutoff_step_oct: cutoff_step,
        second_wet_db,
        peak,
    }
}

/// Writes 16-bit stereo PCM WAV to `path` atomically (a temporary file renamed over it). Samples
/// are scaled by `gain` and clipped to ±1.
///
/// # Errors
/// Any I/O error creating, writing or renaming the file; mismatched channel lengths
/// (`InvalidInput`).
pub fn write_wav_stereo(
    path: &Path,
    left: &[f32],
    right: &[f32],
    rate: u32,
    gain: f32,
) -> std::io::Result<()> {
    if left.len() != right.len() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "left and right differ in length",
        ));
    }
    let frames = left.len() as u32;
    let data_bytes = frames * 4;
    let mut bytes = Vec::with_capacity(44 + data_bytes as usize);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&rate.to_le_bytes());
    bytes.extend_from_slice(&(rate * 4).to_le_bytes());
    bytes.extend_from_slice(&4u16.to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_bytes.to_le_bytes());
    for (l, r) in left.iter().zip(right) {
        for s in [l, r] {
            let v = (s * gain).clamp(-1.0, 1.0);
            bytes.extend_from_slice(&((v * 32767.0).round() as i16).to_le_bytes());
        }
    }
    let tmp = path.with_extension(format!("wav.tmp{}", std::process::id()));
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_are_deterministic_and_finite() {
        let s = CreekScenario::boulder().shortened(1.0);
        let a = render_scenario(&s, RenderMode::After);
        let b = render_scenario(&s, RenderMode::After);
        assert_eq!(a.left, b.left);
        assert_eq!(a.left.len(), RENDER_RATE as usize);
        assert!(a.left.iter().chain(&a.right).all(|v| v.is_finite()));
        assert!(a.metrics.peak > 0.0 && a.metrics.peak < 4.0);
    }

    #[test]
    fn wav_writer_writes_a_valid_header() {
        let dir = regia_test_utils::unique_temp_dir("acoustics-wav");
        let path = dir.join("t.wav");
        write_wav_stereo(&path, &[0.0, 0.5], &[0.0, -0.5], 48_000, 1.0).expect("write");
        let bytes = std::fs::read(&path).expect("read");
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(bytes.len(), 44 + 8);
        assert_eq!(i16::from_le_bytes([bytes[48], bytes[49]]), 16384);
        assert!(write_wav_stereo(&path, &[0.0], &[], 48_000, 1.0).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shortened_paths_end_where_the_walk_was() {
        let s = CreekScenario::demo();
        let (at, _) = s.path.at(6.0);
        let short = s.clone().shortened(6.0);
        assert_eq!(short.path.seconds, 6.0);
        let (end, _) = short.path.at(6.0);
        assert!(end.distance(at) < 1e-3, "{end} vs {at}");
    }
}
