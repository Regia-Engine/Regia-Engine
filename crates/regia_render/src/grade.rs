// SPDX-License-Identifier: MIT OR Apache-2.0
// Ported from LightCraft (https://github.com/storytold/lightcraft, commit bb23c0d718c786d538b6de440dfb9464b9977c8e, MIT OR Apache-2.0),
// crates/color/src/spline.rs, crates/gpu/src/wgsl/finish.wgsl and crates/gpu/src/wgsl/map.wgsl,
// and from craft-develop (https://github.com/storytold/craft-libs, commit b2d2a1e948c43d95aa769d4f0a06fe6b869edc39, MIT OR Apache-2.0),
// crates/develop/src/curve.rs.
// Copyright (c) 2026 ArtCraft Team and the LightCraft contributors.
// Dual-licensed MIT OR Apache-2.0; used here under the MIT licence (see docs/ported-sources.toml).
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without restriction,
// including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so,
// subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or substantial
// portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT
// LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN
// NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY,
// WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
// SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
//! Photographic grade on top of lift / gamma / gain.
//!
//! Global ops (parametric tone, point curves, an 8-band OkLCh mixer, vibrance, 3-way wheels,
//! whites and blacks) run in display-encoded 0..1 and bake into the existing 3D grading LUT, so a
//! frame pays nothing per pixel beyond the LUT sample that is already there. Local highlights,
//! shadows and clarity are a separate half-resolution guided filter on log luminance
//! ([`apply_local_tone`] is the CPU reference the GPU pass matches).
//!
//! The default [`PhotographicGrade`] is the identity: every amount is 0, the point curves are
//! `y = x`, and the image is unchanged.
//!
//! # Sources
//!
//! Monotone cubic interpolation is Fritsch and Carlson, "Monotone Piecewise Cubic Interpolation",
//! SIAM J. Numer. Anal. 17, 1980. Control points that are not already monotone are projected onto
//! a non-decreasing sequence (a cubic cannot pass through an inverting set and stay monotone), and
//! the curve then passes through that projection.
//!
//! OkLab is Ottosson, "A perceptual color space for image processing", 2020, with the published
//! linear-sRGB matrices. The guided filter is He, Sun and Tang, "Guided Image Filtering",
//! TPAMI 2013, self-guided on log luminance.

use crate::lut::ColorLut;
use crate::post::{ColorGrade, PostSettings};
use crate::profile::RenderProfile;

/// Edge of the baked grading LUT. User LUT edges stay at most [`ColorLut::MAX_SIZE`].
pub const GRADE_LUT_EDGE: u32 = 33;

/// Samples in the parametric tone LUT.
const PARAM_LUT: usize = 1024;
/// Samples in the whites / blacks LUT.
const TOE_LUT: usize = 256;
/// Half-resolution box radius of the local-tone base, in half-resolution pixels.
pub const LOCAL_TONE_BASE_RADIUS: u32 = 4;
/// Guided-filter epsilon of the base, in log2 stops. A hard edge has variance far above this,
/// so the filter keeps the step (`a ≈ 1`) instead of ringing.
pub const LOCAL_TONE_BASE_EPS: f32 = 1.0e-3;
/// Half-resolution box radius of the clarity base.
pub const LOCAL_TONE_CLARITY_RADIUS: u32 = 12;
/// Guided-filter epsilon of the clarity base. Larger than the tone epsilon, so clarity follows
/// the broad shape and the mid-tone detail stays in the residual.
pub const LOCAL_TONE_CLARITY_EPS: f32 = 0.04;
/// Middle grey the log luminance is taken against.
pub const LOCAL_TONE_GREY: f32 = 0.18;

const PI: f32 = std::f32::consts::PI;

/// Which curve [`sample_curve`] evaluates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GradeCurve {
    /// The master point curve (the eight knots, not the hue-preserving RGB compose).
    Master,
    /// The red point curve.
    Red,
    /// The green point curve.
    Green,
    /// The blue point curve.
    Blue,
    /// The parametric shadows / darks / lights / highlights curve.
    Parametric,
}

impl GradeCurve {
    /// Parses a `render.get_curve` name. `None` when `name` is not one of the five curves.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "master" => Some(Self::Master),
            "red" => Some(Self::Red),
            "green" => Some(Self::Green),
            "blue" => Some(Self::Blue),
            "parametric" => Some(Self::Parametric),
            _ => None,
        }
    }
}

/// Photographic grading settings. Amounts are −100..100 unless a field says otherwise.
/// Splits are percents. Point curves are eight output values at `x = i / 7`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PhotographicGrade {
    /// Parametric shadow amount, −100..100.
    pub curve_shadows: f32,
    /// Parametric darks amount, −100..100.
    pub curve_darks: f32,
    /// Parametric lights amount, −100..100.
    pub curve_lights: f32,
    /// Parametric highlights amount, −100..100.
    pub curve_highlights: f32,
    /// Shadow/darks split, percent (default 25).
    pub split_shadows: f32,
    /// Darks/lights split, percent (default 50).
    pub split_darks: f32,
    /// Lights/highlights split, percent (default 75).
    pub split_lights: f32,
    /// Master point curve, eight Y values at uniform X.
    pub curve_master: [f32; 8],
    /// Red point curve.
    pub curve_red: [f32; 8],
    /// Green point curve.
    pub curve_green: [f32; 8],
    /// Blue point curve.
    pub curve_blue: [f32; 8],
    /// Per-band hue shift, −100..100, bands red, orange, yellow, green, aqua, blue, purple, magenta.
    pub mixer_hue: [f32; 8],
    /// Per-band saturation, −100..100.
    pub mixer_sat: [f32; 8],
    /// Per-band luminance, −100..100.
    pub mixer_lum: [f32; 8],
    /// Vibrance, −100..100. Positive vibrance protects a skin-hue lobe.
    pub vibrance: f32,
    /// Shadow wheel `(hue degrees, saturation 0..100, luminance −100..100)`.
    pub wheel_shadows: [f32; 3],
    /// Mid-tone wheel, same layout as [`Self::wheel_shadows`].
    pub wheel_midtones: [f32; 3],
    /// Highlight wheel, same layout as [`Self::wheel_shadows`].
    pub wheel_highlights: [f32; 3],
    /// How wide the three wheels overlap, 0..100 (default 50).
    pub wheel_blending: f32,
    /// Shifts the shadow/highlight split, −100..100 (default 0).
    pub wheel_balance: f32,
    /// White point, −100..100. Positive raises tones above mid grey.
    pub whites: f32,
    /// Black point, −100..100. Positive raises tones below mid grey.
    pub blacks: f32,
    /// Local highlight recovery, −100..100. Negative pulls blown tones down.
    pub local_highlights: f32,
    /// Local shadow recovery, −100..100.
    pub local_shadows: f32,
    /// Mid-tone local contrast, −100..100.
    pub clarity: f32,
    /// `Some(true)` forces the local pass on, `Some(false)` forces it off, `None` follows the
    /// quality tier ([`RenderProfile::allows_local_tone`]).
    pub local_tone: Option<bool>,
}

impl Default for PhotographicGrade {
    fn default() -> Self {
        Self {
            curve_shadows: 0.0,
            curve_darks: 0.0,
            curve_lights: 0.0,
            curve_highlights: 0.0,
            split_shadows: 25.0,
            split_darks: 50.0,
            split_lights: 75.0,
            curve_master: identity_knots(),
            curve_red: identity_knots(),
            curve_green: identity_knots(),
            curve_blue: identity_knots(),
            mixer_hue: [0.0; 8],
            mixer_sat: [0.0; 8],
            mixer_lum: [0.0; 8],
            vibrance: 0.0,
            wheel_shadows: [0.0; 3],
            wheel_midtones: [0.0; 3],
            wheel_highlights: [0.0; 3],
            wheel_blending: 50.0,
            wheel_balance: 0.0,
            whites: 0.0,
            blacks: 0.0,
            local_highlights: 0.0,
            local_shadows: 0.0,
            clarity: 0.0,
            local_tone: None,
        }
    }
}

impl PhotographicGrade {
    /// Finite amounts inside their ranges, monotone point curves, and ordered splits.
    #[must_use]
    pub fn sanitized(self) -> Self {
        let mut s = self;
        s.curve_shadows = amt(s.curve_shadows);
        s.curve_darks = amt(s.curve_darks);
        s.curve_lights = amt(s.curve_lights);
        s.curve_highlights = amt(s.curve_highlights);
        s.vibrance = amt(s.vibrance);
        s.whites = amt(s.whites);
        s.blacks = amt(s.blacks);
        s.local_highlights = amt(s.local_highlights);
        s.local_shadows = amt(s.local_shadows);
        s.clarity = amt(s.clarity);
        s.split_shadows = split_or(s.split_shadows, 25.0);
        s.split_darks = split_or(s.split_darks, 50.0);
        s.split_lights = split_or(s.split_lights, 75.0);
        if s.split_darks < s.split_shadows {
            s.split_darks = s.split_shadows;
        }
        if s.split_lights < s.split_darks {
            s.split_lights = s.split_darks;
        }
        s.wheel_blending = if s.wheel_blending.is_finite() {
            s.wheel_blending.clamp(0.0, 100.0)
        } else {
            50.0
        };
        s.wheel_balance = amt(s.wheel_balance);
        for wheel in [
            &mut s.wheel_shadows,
            &mut s.wheel_midtones,
            &mut s.wheel_highlights,
        ] {
            if !wheel[0].is_finite() {
                wheel[0] = 0.0;
            }
            wheel[1] = if wheel[1].is_finite() {
                wheel[1].clamp(0.0, 100.0)
            } else {
                0.0
            };
            wheel[2] = amt(wheel[2]);
        }
        for curve in [
            &mut s.curve_master,
            &mut s.curve_red,
            &mut s.curve_green,
            &mut s.curve_blue,
        ] {
            enforce_curve_knots(curve);
        }
        for band in [&mut s.mixer_hue, &mut s.mixer_sat, &mut s.mixer_lum] {
            for v in band.iter_mut() {
                *v = amt(*v);
            }
        }
        s
    }

    /// No global op changes a pixel. Splits, wheel blending and balance are ignored while the
    /// amounts that use them are zero. Local amounts are not part of the LUT.
    #[must_use]
    pub fn global_is_identity(&self) -> bool {
        let s = self.sanitized();
        s.curve_shadows == 0.0
            && s.curve_darks == 0.0
            && s.curve_lights == 0.0
            && s.curve_highlights == 0.0
            && knots_are_identity(&s.curve_master)
            && knots_are_identity(&s.curve_red)
            && knots_are_identity(&s.curve_green)
            && knots_are_identity(&s.curve_blue)
            && s.mixer_hue == [0.0; 8]
            && s.mixer_sat == [0.0; 8]
            && s.mixer_lum == [0.0; 8]
            && s.vibrance == 0.0
            && wheel_is_neutral(s.wheel_shadows)
            && wheel_is_neutral(s.wheel_midtones)
            && wheel_is_neutral(s.wheel_highlights)
            && s.whites == 0.0
            && s.blacks == 0.0
    }

    /// Highlights, shadows and clarity are all zero, so the local pass is a copy.
    #[must_use]
    pub fn local_is_identity(&self) -> bool {
        let s = self.sanitized();
        s.local_highlights == 0.0 && s.local_shadows == 0.0 && s.clarity == 0.0
    }
}

/// Projects eight curve knots onto a non-decreasing sequence in 0..1. A non-finite knot becomes 0
/// before the running maximum.
pub fn enforce_curve_knots(y: &mut [f32; 8]) {
    let mut prev = 0.0f32;
    for v in y.iter_mut() {
        let t = if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 };
        let t = t.max(prev);
        *v = t;
        prev = t;
    }
}

/// Samples one curve at `x` in 0..1. `master` / `red` / `green` / `blue` are the monotone spline
/// through that curve's knots. `parametric` is the shadows/darks/lights/highlights curve.
#[must_use]
pub fn sample_curve(photo: &PhotographicGrade, curve: GradeCurve, x: f32) -> f32 {
    let photo = photo.sanitized();
    let x = if x.is_finite() { x.clamp(0.0, 1.0) } else { 0.0 };
    match curve {
        GradeCurve::Master => curve_from_knots(photo.curve_master).eval(f64::from(x)) as f32,
        GradeCurve::Red => curve_from_knots(photo.curve_red).eval(f64::from(x)) as f32,
        GradeCurve::Green => curve_from_knots(photo.curve_green).eval(f64::from(x)) as f32,
        GradeCurve::Blue => curve_from_knots(photo.curve_blue).eval(f64::from(x)) as f32,
        GradeCurve::Parametric => ParametricCurve::from_grade(&photo).at(x),
    }
}

/// Display-encoded grade: lift/gamma/gain, whites/blacks, parametric curve, hue-preserving master
/// curve, per-channel curves, then OkLCh mixer, vibrance and wheels. Identity settings return
/// `rgb` unchanged.
#[must_use]
pub fn apply_display(grade: &ColorGrade, rgb: [f32; 3]) -> [f32; 3] {
    Prepared::new(grade).apply(rgb)
}

/// Content key of a baked grade LUT: lift/gamma/gain, the global photographic settings, and the
/// user LUT key. Local amounts are not included.
#[must_use]
pub fn grade_lut_key(grade: &ColorGrade, user_key: Option<u64>) -> u64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    let photo = grade.photo.sanitized();
    for v in grade.lift.into_iter().chain(grade.gamma).chain(grade.gain) {
        v.to_bits().hash(&mut hasher);
    }
    for v in [
        photo.curve_shadows,
        photo.curve_darks,
        photo.curve_lights,
        photo.curve_highlights,
        photo.split_shadows,
        photo.split_darks,
        photo.split_lights,
        photo.vibrance,
        photo.wheel_blending,
        photo.wheel_balance,
        photo.whites,
        photo.blacks,
    ] {
        v.to_bits().hash(&mut hasher);
    }
    for row in [
        photo.curve_master,
        photo.curve_red,
        photo.curve_green,
        photo.curve_blue,
        photo.mixer_hue,
        photo.mixer_sat,
        photo.mixer_lum,
    ] {
        for v in row {
            v.to_bits().hash(&mut hasher);
        }
    }
    for wheel in [photo.wheel_shadows, photo.wheel_midtones, photo.wheel_highlights] {
        for v in wheel {
            v.to_bits().hash(&mut hasher);
        }
    }
    user_key.is_some().hash(&mut hasher);
    user_key.unwrap_or(0).hash(&mut hasher);
    hasher.finish()
}

/// Bakes [`apply_display`] into a `GRADE_LUT_EDGE`³ LUT, then samples `user` with the same
/// texel-centre mapping the post shader uses.
#[must_use]
pub fn bake_grade_lut(grade: &ColorGrade, user: Option<&ColorLut>) -> ColorLut {
    let prepared = Prepared::new(grade);
    ColorLut::from_fn(GRADE_LUT_EDGE, |rgb| {
        let c = prepared.apply(rgb);
        match user {
            Some(lut) => sample_lut(lut, c),
            None => c,
        }
    })
}

/// Zeros local highlights, shadows and clarity when the tier disallows the pass, unless
/// `photo.local_tone` forces it. `Some(false)` always zeros them. Amounts of 0 already skip the
/// pass. Android also skips unless the grade forces the pass on (a backstop beside the tier).
pub fn gate_local_tone(post: &mut PostSettings, profile: &RenderProfile) {
    let force = post.grade.photo.local_tone;
    let disallow = match force {
        Some(true) => false,
        Some(false) => true,
        None => !profile.allows_local_tone() || cfg!(target_os = "android"),
    };
    if disallow {
        post.grade.photo.local_highlights = 0.0;
        post.grade.photo.local_shadows = 0.0;
        post.grade.photo.clarity = 0.0;
    }
}

/// CPU reference of the local tone pass. `pixels` is row-major linear RGB (the exposed image).
/// A zero amount, a zero size, or a length that is not `width * height` leaves `pixels` as it is.
pub fn apply_local_tone(pixels: &mut [[f32; 3]], width: usize, height: usize, photo: &PhotographicGrade) {
    let photo = photo.sanitized();
    if photo.local_is_identity() || width == 0 || height == 0 || pixels.len() != width * height {
        return;
    }
    let log_full: Vec<f32> = pixels.iter().copied().map(log_luma).collect();
    let (half, hw, hh) = downsample(&log_full, width, height);
    let base = guided(
        &half,
        hw,
        hh,
        LOCAL_TONE_BASE_RADIUS as usize,
        LOCAL_TONE_BASE_EPS,
    );
    let base = upsample(&base, hw, hh, width, height);
    let clar = if photo.clarity != 0.0 {
        let c = guided(
            &half,
            hw,
            hh,
            LOCAL_TONE_CLARITY_RADIUS as usize,
            LOCAL_TONE_CLARITY_EPS,
        );
        upsample(&c, hw, hh, width, height)
    } else {
        vec![0.0; width * height]
    };
    let highlights = photo.local_highlights / 100.0;
    let shadows = photo.local_shadows / 100.0;
    let clarity = photo.clarity / 100.0;
    for (i, px) in pixels.iter_mut().enumerate() {
        let delta = local_delta(log_full[i], base[i], clar[i], highlights, shadows, clarity);
        let scale = exp2(delta);
        for c in px {
            *c *= scale;
        }
    }
}

/// Log-luminance change applied by the local pass, in stops. `highlights`, `shadows` and
/// `clarity` are fractions of ±1 (the slider divided by 100).
#[must_use]
pub fn local_delta(log_lum: f32, base: f32, clar: f32, highlights: f32, shadows: f32, clarity: f32) -> f32 {
    let ws = 1.0 - smoothstep(-4.8, 0.3, base);
    let wh = smoothstep(-1.0, 2.8, base);
    let mut delta = shadows * 1.7 * ws * ws.sqrt() + highlights * 1.7 * wh;
    if clarity != 0.0 {
        let det = (log_lum - clar).clamp(-2.5, 2.5);
        let mid = exp_neg((base / 3.2) * (base / 3.2));
        delta += clarity * 0.85 * det * (0.35 + 0.65 * mid);
    }
    delta
}

fn amt(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(-100.0, 100.0)
    } else {
        0.0
    }
}

fn split_or(v: f32, fallback: f32) -> f32 {
    if v.is_finite() {
        v.clamp(0.0, 100.0)
    } else {
        fallback
    }
}

fn identity_knots() -> [f32; 8] {
    let mut y = [0.0; 8];
    for (i, slot) in y.iter_mut().enumerate() {
        *slot = i as f32 / 7.0;
    }
    y
}

fn knots_are_identity(y: &[f32; 8]) -> bool {
    y.iter()
        .enumerate()
        .all(|(i, v)| (*v - i as f32 / 7.0).abs() <= 1.0e-5)
}

fn wheel_is_neutral(wheel: [f32; 3]) -> bool {
    wheel[1] == 0.0 && wheel[2] == 0.0
}

fn curve_from_knots(y: [f32; 8]) -> MonotoneCurve {
    let pts: Vec<(f64, f64)> = (0..8).map(|i| (i as f64 / 7.0, f64::from(y[i]))).collect();
    MonotoneCurve::from_points(&pts)
}

/// Fritsch–Carlson monotone cubic. Fewer than two finite points is the identity line.
struct MonotoneCurve {
    x: Vec<f64>,
    y: Vec<f64>,
    m: Vec<f64>,
}

impl MonotoneCurve {
    fn identity() -> Self {
        Self {
            x: vec![0.0, 1.0],
            y: vec![0.0, 1.0],
            m: vec![1.0, 1.0],
        }
    }

    fn from_points(points: &[(f64, f64)]) -> Self {
        let mut pts: Vec<(f64, f64)> = points
            .iter()
            .copied()
            .filter(|(x, y)| x.is_finite() && y.is_finite())
            .collect();
        if pts.len() < 2 {
            return Self::identity();
        }
        pts.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut dedup: Vec<(f64, f64)> = Vec::with_capacity(pts.len());
        for (x, y) in pts {
            if let Some((px, _)) = dedup.last()
                && (x - px).abs() <= 1.0e-9
            {
                continue;
            }
            dedup.push((x, y));
        }
        if dedup.len() < 2 {
            return Self::identity();
        }
        let mut prev = f64::NEG_INFINITY;
        for (_, y) in &mut dedup {
            if *y < prev {
                *y = prev;
            }
            prev = *y;
        }
        let n = dedup.len();
        let x: Vec<f64> = dedup.iter().map(|p| p.0).collect();
        let y: Vec<f64> = dedup.iter().map(|p| p.1).collect();
        let d: Vec<f64> = x
            .windows(2)
            .zip(y.windows(2))
            .map(|(xs, ys)| (ys[1] - ys[0]) / (xs[1] - xs[0]))
            .collect();
        let mut m = vec![0.0; n];
        m[0] = d[0];
        m[n - 1] = d[n - 2];
        for i in 1..n - 1 {
            if d[i - 1] * d[i] <= 0.0 {
                m[i] = 0.0;
            } else {
                m[i] = (d[i - 1] + d[i]) * 0.5;
            }
        }
        for i in 0..n - 1 {
            if d[i] == 0.0 {
                m[i] = 0.0;
                m[i + 1] = 0.0;
            } else {
                let a = m[i] / d[i];
                let b = m[i + 1] / d[i];
                let h = a * a + b * b;
                if h > 9.0 {
                    let t = 3.0 / h.sqrt();
                    m[i] = t * a * d[i];
                    m[i + 1] = t * b * d[i];
                }
            }
        }
        Self { x, y, m }
    }

    fn eval(&self, xq: f64) -> f64 {
        let n = self.x.len();
        if n == 0 {
            return xq.clamp(0.0, 1.0);
        }
        if xq <= self.x[0] {
            return self.y[0];
        }
        if xq >= self.x[n - 1] {
            return self.y[n - 1];
        }
        let mut lo = 0usize;
        let mut hi = n - 1;
        while hi - lo > 1 {
            let mid = (lo + hi) / 2;
            if self.x[mid] <= xq {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        let h = self.x[hi] - self.x[lo];
        let t = (xq - self.x[lo]) / h;
        let t2 = t * t;
        let t3 = t2 * t;
        let h00 = 2.0 * t3 - 3.0 * t2 + 1.0;
        let h10 = t3 - 2.0 * t2 + t;
        let h01 = -2.0 * t3 + 3.0 * t2;
        let h11 = t3 - t2;
        h00 * self.y[lo] + h10 * h * self.m[lo] + h01 * self.y[hi] + h11 * h * self.m[hi]
    }
}

struct ParametricCurve {
    lut: [f32; PARAM_LUT],
}

impl ParametricCurve {
    fn from_grade(photo: &PhotographicGrade) -> Self {
        let regions = [
            (0.0, photo.split_shadows / 100.0, photo.curve_shadows),
            (
                photo.split_shadows / 100.0,
                photo.split_darks / 100.0,
                photo.curve_darks,
            ),
            (
                photo.split_darks / 100.0,
                photo.split_lights / 100.0,
                photo.curve_lights,
            ),
            (photo.split_lights / 100.0, 1.0, photo.curve_highlights),
        ];
        let mut lut = [0.0; PARAM_LUT];
        let mut prev = 0.0f32;
        let last = (PARAM_LUT - 1) as f32;
        for (i, slot) in lut.iter_mut().enumerate() {
            let x = i as f32 / last;
            let mut d = 0.0f32;
            for (a, b, amount) in regions {
                if amount == 0.0 {
                    continue;
                }
                let ctr = (a + b) * 0.5;
                let half = (b - a) * 0.75 + 0.05;
                if half <= 1.0e-6 {
                    continue;
                }
                let t = ((x - ctr) / half).clamp(-1.0, 1.0);
                d += (amount / 100.0) * 0.22 * (0.5 + 0.5 * (t * PI).cos());
            }
            let y = (x + d * 4.0 * x * (1.0 - x)).clamp(0.0, 1.0);
            prev = prev.max(y);
            *slot = prev;
        }
        Self { lut }
    }

    fn at(&self, x: f32) -> f32 {
        let x = if x.is_finite() { x.clamp(0.0, 1.0) } else { 0.0 };
        let p = x * (PARAM_LUT - 1) as f32;
        let i = (p.floor() as usize).min(PARAM_LUT - 2);
        let t = p - i as f32;
        self.lut[i] * (1.0 - t) + self.lut[i + 1] * t
    }
}

fn toe_lut(whites: f32, blacks: f32) -> [f32; TOE_LUT] {
    let w = whites / 100.0;
    let b = blacks / 100.0;
    let mut lut = [0.0; TOE_LUT];
    let mut prev = 0.0f32;
    let last = (TOE_LUT - 1) as f32;
    for (i, slot) in lut.iter_mut().enumerate() {
        let x = i as f32 / last;
        let mut d = 0.0f32;
        if b != 0.0 {
            let t = (x / 0.5).clamp(0.0, 1.0);
            let window = 0.5 + 0.5 * (t * PI).cos();
            d += b * 0.25 * window;
        }
        if w != 0.0 {
            let t = ((x - 0.5) / 0.5).clamp(0.0, 1.0);
            let window = 0.5 - 0.5 * (t * PI).cos();
            d += w * 0.25 * window;
        }
        let y = (x + d).clamp(0.0, 1.0);
        prev = prev.max(y);
        *slot = prev;
    }
    lut
}

fn sample_toe(lut: &[f32; TOE_LUT], x: f32) -> f32 {
    let x = if x.is_finite() { x.clamp(0.0, 1.0) } else { 0.0 };
    let p = x * (TOE_LUT - 1) as f32;
    let i = (p.floor() as usize).min(TOE_LUT - 2);
    let t = p - i as f32;
    lut[i] * (1.0 - t) + lut[i + 1] * t
}

struct Prepared {
    lift: [f32; 3],
    gamma: [f32; 3],
    gain: [f32; 3],
    toe: [f32; TOE_LUT],
    parametric: ParametricCurve,
    master: MonotoneCurve,
    red: MonotoneCurve,
    green: MonotoneCurve,
    blue: MonotoneCurve,
    photo: PhotographicGrade,
    skip_lgg: bool,
    skip_toe: bool,
    skip_parametric: bool,
    skip_master: bool,
    skip_rgb: bool,
    skip_ok: bool,
}

impl Prepared {
    fn new(grade: &ColorGrade) -> Self {
        let photo = grade.photo.sanitized();
        let lift = grade.lift.map(finite0);
        let gamma = grade
            .gamma
            .map(|g| if g.is_finite() { g.max(1.0e-3) } else { 1.0 });
        let gain = grade.gain.map(finite0);
        let skip_lgg = lift == [0.0; 3] && gamma == [1.0; 3] && gain == [1.0; 3];
        let skip_toe = photo.whites == 0.0 && photo.blacks == 0.0;
        let skip_parametric = photo.curve_shadows == 0.0
            && photo.curve_darks == 0.0
            && photo.curve_lights == 0.0
            && photo.curve_highlights == 0.0;
        let skip_master = knots_are_identity(&photo.curve_master);
        let skip_rgb = knots_are_identity(&photo.curve_red)
            && knots_are_identity(&photo.curve_green)
            && knots_are_identity(&photo.curve_blue);
        let skip_ok = photo.mixer_hue == [0.0; 8]
            && photo.mixer_sat == [0.0; 8]
            && photo.mixer_lum == [0.0; 8]
            && photo.vibrance == 0.0
            && wheel_is_neutral(photo.wheel_shadows)
            && wheel_is_neutral(photo.wheel_midtones)
            && wheel_is_neutral(photo.wheel_highlights);
        Self {
            lift,
            gamma,
            gain,
            toe: toe_lut(photo.whites, photo.blacks),
            parametric: ParametricCurve::from_grade(&photo),
            master: curve_from_knots(photo.curve_master),
            red: curve_from_knots(photo.curve_red),
            green: curve_from_knots(photo.curve_green),
            blue: curve_from_knots(photo.curve_blue),
            photo,
            skip_lgg,
            skip_toe,
            skip_parametric,
            skip_master,
            skip_rgb,
            skip_ok,
        }
    }

    fn apply(&self, rgb: [f32; 3]) -> [f32; 3] {
        let mut c = rgb.map(finite0);
        if !self.skip_lgg {
            for (i, ch) in c.iter_mut().enumerate() {
                *ch = apply_lgg(*ch, self.lift[i], self.gamma[i], self.gain[i]);
            }
        }
        if !self.skip_toe {
            for ch in &mut c {
                *ch = sample_toe(&self.toe, *ch);
            }
        }
        if !self.skip_parametric {
            for ch in &mut c {
                *ch = self.parametric.at(*ch);
            }
        }
        if !self.skip_master {
            c = hue_preserving(c, &self.master);
        }
        if !self.skip_rgb {
            c[0] = self.red.eval(f64::from(c[0].clamp(0.0, 1.0))) as f32;
            c[1] = self.green.eval(f64::from(c[1].clamp(0.0, 1.0))) as f32;
            c[2] = self.blue.eval(f64::from(c[2].clamp(0.0, 1.0))) as f32;
        }
        if !self.skip_ok {
            c = apply_oklch(c, &self.photo);
        }
        c
    }
}

fn finite0(v: f32) -> f32 {
    if v.is_finite() { v } else { 0.0 }
}

fn apply_lgg(x: f32, lift: f32, gamma: f32, gain: f32) -> f32 {
    let y = gain * (x + lift * (1.0 - x));
    if y <= 0.0 { 0.0 } else { y.powf(1.0 / gamma) }
}

fn hue_preserving(rgb: [f32; 3], curve: &MonotoneCurve) -> [f32; 3] {
    let mut min_i = 0usize;
    let mut max_i = 0usize;
    for i in 1..3 {
        if rgb[i] < rgb[min_i] {
            min_i = i;
        }
        if rgb[i] > rgb[max_i] {
            max_i = i;
        }
    }
    let lo = rgb[min_i].clamp(0.0, 1.0);
    let hi = rgb[max_i].clamp(0.0, 1.0);
    let new_lo = curve.eval(f64::from(lo)) as f32;
    let new_hi = curve.eval(f64::from(hi)) as f32;
    if (hi - lo).abs() < 1.0e-6 {
        return [new_lo; 3];
    }
    let scale = (new_hi - new_lo) / (hi - lo);
    rgb.map(|v| new_lo + (v - lo) * scale)
}

fn srgb_to_linear(c: f32) -> f32 {
    let c = c.clamp(0.0, 1.0);
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_to_srgb(c: f32) -> f32 {
    let c = c.max(0.0);
    if c <= 0.003_130_8 {
        (c * 12.92).clamp(0.0, 1.0)
    } else {
        (1.055 * c.powf(1.0 / 2.4) - 0.055).clamp(0.0, 1.0)
    }
}

fn linear_srgb_to_oklab(c: [f32; 3]) -> [f32; 3] {
    let r = f64::from(c[0].max(0.0));
    let g = f64::from(c[1].max(0.0));
    let b = f64::from(c[2].max(0.0));
    let l = (0.412_221_470_8 * r + 0.536_332_536_3 * g + 0.051_445_992_9 * b).cbrt();
    let m = (0.211_903_498_2 * r + 0.680_699_545_1 * g + 0.107_396_956_6 * b).cbrt();
    let s = (0.088_302_461_9 * r + 0.281_718_837_6 * g + 0.629_978_700_5 * b).cbrt();
    let ll = 0.210_454_255_3 * l + 0.793_617_785_0 * m - 0.004_072_046_8 * s;
    let a = 1.977_998_495_1 * l - 2.428_592_205_0 * m + 0.450_593_709_9 * s;
    let bb = 0.025_904_037_1 * l + 0.782_771_766_2 * m - 0.808_675_766_0 * s;
    [ll as f32, a as f32, bb as f32]
}

fn oklab_to_linear_srgb(lab: [f32; 3]) -> [f32; 3] {
    let l = f64::from(lab[0]);
    let a = f64::from(lab[1]);
    let b = f64::from(lab[2]);
    let lp = l + 0.396_337_777_4 * a + 0.215_803_757_3 * b;
    let mp = l - 0.105_561_345_8 * a - 0.063_854_172_8 * b;
    let sp = l - 0.089_484_177_5 * a - 1.291_485_548_0 * b;
    let l3 = lp * lp * lp;
    let m3 = mp * mp * mp;
    let s3 = sp * sp * sp;
    let r = 4.076_741_662_1 * l3 - 3.307_711_591_3 * m3 + 0.230_969_929_2 * s3;
    let g = -1.268_438_004_6 * l3 + 2.609_757_401_1 * m3 - 0.341_319_396_5 * s3;
    let bb = -0.004_196_086_3 * l3 - 0.703_418_614_7 * m3 + 1.707_614_701_0 * s3;
    [r as f32, g as f32, bb as f32]
}

fn oklab_to_lch(lab: [f32; 3]) -> [f32; 3] {
    let c = lab[1].hypot(lab[2]);
    let h = if c == 0.0 { 0.0 } else { lab[2].atan2(lab[1]) };
    [lab[0], c, h]
}

fn lch_to_oklab(lch: [f32; 3]) -> [f32; 3] {
    [lch[0], lch[1] * lch[2].cos(), lch[1] * lch[2].sin()]
}

fn wrap_angle(a: f32) -> f32 {
    let tau = PI * 2.0;
    let mut x = a % tau;
    if x > PI {
        x -= tau;
    }
    if x <= -PI {
        x += tau;
    }
    x
}

fn wrap_positive(a: f32) -> f32 {
    let tau = PI * 2.0;
    let mut x = a % tau;
    if x < 0.0 {
        x += tau;
    }
    x
}

/// OkLCh hue of a saturated sRGB colour at the given hue in degrees.
fn oklch_hue_of_srgb_hue(deg: f32) -> f32 {
    let h = deg.rem_euclid(360.0) / 60.0;
    let sector = h.floor() as i32;
    let f = h - sector as f32;
    let (r, g, b) = match sector {
        0 => (1.0, f, 0.0),
        1 => (1.0 - f, 1.0, 0.0),
        2 => (0.0, 1.0, f),
        3 => (0.0, 1.0 - f, 1.0),
        4 => (f, 0.0, 1.0),
        _ => (1.0, 0.0, 1.0 - f),
    };
    let rgb = [srgb_to_linear(r), srgb_to_linear(g), srgb_to_linear(b)];
    oklab_to_lch(linear_srgb_to_oklab(rgb))[2]
}

fn mixer_centers() -> [f32; 8] {
    const HUES: [f32; 8] = [0.0, 30.0, 60.0, 120.0, 180.0, 225.0, 270.0, 315.0];
    let mut c = [0.0; 8];
    for (i, h) in HUES.iter().enumerate() {
        c[i] = oklch_hue_of_srgb_hue(*h);
    }
    c
}

fn skin_hue() -> f32 {
    // A mid brown in linear sRGB. The positive-vibrance mask is a lobe around this OkLCh hue.
    oklab_to_lch(linear_srgb_to_oklab([0.76, 0.45, 0.32]))[2]
}

fn band_weights(hue: f32, centers: [f32; 8]) -> [f32; 8] {
    let mut w = [0.0; 8];
    for i in 0..8 {
        let j = (i + 1) % 8;
        let span = wrap_positive(centers[j] - centers[i]).max(1.0e-6);
        let d = wrap_positive(hue - centers[i]);
        if d <= span + 1.0e-4 {
            let t = (d / span).clamp(0.0, 1.0);
            let s = 0.5 - 0.5 * (t * PI).cos();
            w[i] = 1.0 - s;
            w[j] = s;
            break;
        }
    }
    w
}

fn wheel_offset(wheel: [f32; 3]) -> [f32; 3] {
    let hue = wheel[0].to_radians();
    let sat = wheel[1] / 100.0;
    let lum = wheel[2] / 100.0;
    let mag = 0.4 * sat;
    [mag * hue.cos(), mag * hue.sin(), 0.5 * lum]
}

fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = if (e1 - e0).abs() < 1.0e-8 {
        if x < e0 { 0.0 } else { 1.0 }
    } else {
        ((x - e0) / (e1 - e0)).clamp(0.0, 1.0)
    };
    t * t * (3.0 - 2.0 * t)
}

fn apply_oklch(rgb: [f32; 3], photo: &PhotographicGrade) -> [f32; 3] {
    let linear = rgb.map(srgb_to_linear);
    let lab = linear_srgb_to_oklab(linear);
    let mut lch = oklab_to_lch(lab);
    let centers = mixer_centers();
    let w = band_weights(lch[2], centers);
    let mut dh = 0.0f32;
    let mut ds = 0.0f32;
    let mut dl = 0.0f32;
    for (i, wi) in w.iter().enumerate() {
        dh += wi * photo.mixer_hue[i] / 100.0 * (PI / 3.0);
        ds += wi * photo.mixer_sat[i] / 100.0;
        dl += wi * photo.mixer_lum[i] / 100.0 * 0.25;
    }
    let chroma_w = (lch[1] / 0.12).min(1.0);
    lch[2] += dh * chroma_w;
    lch[1] = (lch[1] * (1.0 + ds).max(0.0)).max(0.0);
    lch[0] += dl * chroma_w * lch[0].max(0.05).sqrt();

    let vib = photo.vibrance / 100.0;
    if vib != 0.0 {
        let low = 1.0 - (lch[1] / 0.22).clamp(0.0, 1.0);
        let mut skin = 1.0f32;
        if vib > 0.0 {
            let q = wrap_angle(lch[2] - skin_hue()) / 0.35;
            skin = 1.0 - 0.6 * exp_neg(q * q);
        }
        lch[1] = (lch[1] * (1.0 + vib * low * low * skin * 1.2).max(0.0)).max(0.0);
    }

    if !wheel_is_neutral(photo.wheel_shadows)
        || !wheel_is_neutral(photo.wheel_midtones)
        || !wheel_is_neutral(photo.wheel_highlights)
    {
        let blending = photo.wheel_blending / 100.0;
        let balance = photo.wheel_balance / 100.0;
        let m = 0.5 - balance * 0.25;
        let width = 0.15 + blending * 0.5;
        let ws = 1.0 - smoothstep(m - width, m + width * 0.25, lch[0]);
        let wh = smoothstep(m - width * 0.25, m + width, lch[0]);
        let wm = (1.0 - ws - wh).max(0.0);
        let shadows = wheel_offset(photo.wheel_shadows);
        let mids = wheel_offset(photo.wheel_midtones);
        let highs = wheel_offset(photo.wheel_highlights);
        let da = ws * shadows[0] + wm * mids[0] + wh * highs[0];
        let db = ws * shadows[1] + wm * mids[1] + wh * highs[1];
        let d_l = ws * shadows[2] + wm * mids[2] + wh * highs[2];
        let mut lab = lch_to_oklab(lch);
        lab[0] += d_l;
        lab[1] += da;
        lab[2] += db;
        lch = oklab_to_lch(lab);
    }

    let out = oklab_to_linear_srgb(lch_to_oklab(lch));
    out.map(linear_to_srgb)
}

fn exp_neg(x: f32) -> f32 {
    (-x).exp()
}

fn exp2(x: f32) -> f32 {
    (x * std::f32::consts::LN_2).exp()
}

fn sample_lut(lut: &ColorLut, rgb: [f32; 3]) -> [f32; 3] {
    let n = lut.size();
    let nf = n as f32;
    let p = rgb.map(|c| {
        let c = if c.is_finite() { c.clamp(0.0, 1.0) } else { 0.0 };
        c * (nf - 1.0)
    });
    let data = lut.data();
    let n = n as usize;
    let coord = |t: f32| {
        let t = t.clamp(0.0, (n - 1) as f32);
        let i = (t.floor() as usize).min(n - 1);
        let j = (i + 1).min(n - 1);
        (i, j, t - i as f32)
    };
    let (r0, r1, fr) = coord(p[0]);
    let (g0, g1, fg) = coord(p[1]);
    let (b0, b1, fb) = coord(p[2]);
    let at = |r: usize, g: usize, b: usize| data[r + g * n + b * n * n];
    let lerp3 = |a: [f32; 3], b: [f32; 3], t: f32| {
        [
            a[0] + (b[0] - a[0]) * t,
            a[1] + (b[1] - a[1]) * t,
            a[2] + (b[2] - a[2]) * t,
        ]
    };
    let c00 = lerp3(at(r0, g0, b0), at(r1, g0, b0), fr);
    let c10 = lerp3(at(r0, g1, b0), at(r1, g1, b0), fr);
    let c01 = lerp3(at(r0, g0, b1), at(r1, g0, b1), fr);
    let c11 = lerp3(at(r0, g1, b1), at(r1, g1, b1), fr);
    lerp3(lerp3(c00, c10, fg), lerp3(c01, c11, fg), fb)
}

fn log_luma(rgb: [f32; 3]) -> f32 {
    let y = 0.2126 * rgb[0].max(0.0) + 0.7152 * rgb[1].max(0.0) + 0.0722 * rgb[2].max(0.0);
    (y.max(1.0e-7) / LOCAL_TONE_GREY).log2()
}

fn downsample(src: &[f32], w: usize, h: usize) -> (Vec<f32>, usize, usize) {
    let hw = w.div_ceil(2);
    let hh = h.div_ceil(2);
    let mut out = vec![0.0; hw * hh];
    for y in 0..hh {
        for x in 0..hw {
            let mut s = 0.0f32;
            let mut n = 0.0f32;
            for dy in 0..2 {
                for dx in 0..2 {
                    let fx = (x * 2 + dx).min(w - 1);
                    let fy = (y * 2 + dy).min(h - 1);
                    s += src[fy * w + fx];
                    n += 1.0;
                }
            }
            out[y * hw + x] = s / n;
        }
    }
    (out, hw, hh)
}

fn box_blur(src: &[f32], w: usize, h: usize, radius: usize) -> Vec<f32> {
    if radius == 0 || w == 0 || h == 0 {
        return src.to_vec();
    }
    let mut tmp = vec![0.0; w * h];
    let inv = 1.0 / (2 * radius + 1) as f32;
    for y in 0..h {
        for x in 0..w {
            let mut s = 0.0f32;
            let x0 = x as isize;
            let r = radius as isize;
            for k in -r..=r {
                let xx = (x0 + k).clamp(0, w as isize - 1) as usize;
                s += src[y * w + xx];
            }
            tmp[y * w + x] = s * inv;
        }
    }
    let mut dst = vec![0.0; w * h];
    for y in 0..h {
        for x in 0..w {
            let mut s = 0.0f32;
            let y0 = y as isize;
            let r = radius as isize;
            for k in -r..=r {
                let yy = (y0 + k).clamp(0, h as isize - 1) as usize;
                s += tmp[yy * w + x];
            }
            dst[y * w + x] = s * inv;
        }
    }
    dst
}

fn guided(p: &[f32], w: usize, h: usize, radius: usize, eps: f32) -> Vec<f32> {
    let p2: Vec<f32> = p.iter().map(|v| v * v).collect();
    let mean = box_blur(p, w, h, radius);
    let corr = box_blur(&p2, w, h, radius);
    let a: Vec<f32> = mean
        .iter()
        .zip(&corr)
        .map(|(m, c)| {
            let v = (c - m * m).max(0.0);
            v / (v + eps)
        })
        .collect();
    let b: Vec<f32> = mean.iter().zip(&a).map(|(m, a)| m * (1.0 - a)).collect();
    let a_b = box_blur(&a, w, h, radius);
    let b_b = box_blur(&b, w, h, radius);
    a_b.iter().zip(&b_b).zip(p).map(|((a, b), p)| a * p + b).collect()
}

fn upsample(half: &[f32], hw: usize, hh: usize, w: usize, h: usize) -> Vec<f32> {
    let mut out = vec![0.0; w * h];
    if hw == 0 || hh == 0 {
        return out;
    }
    for y in 0..h {
        let fy = y as f32 * 0.5;
        let y0 = (fy.floor() as usize).min(hh - 1);
        let y1 = (y0 + 1).min(hh - 1);
        let ty = (fy - y0 as f32).clamp(0.0, 1.0);
        for x in 0..w {
            let fx = x as f32 * 0.5;
            let x0 = (fx.floor() as usize).min(hw - 1);
            let x1 = (x0 + 1).min(hw - 1);
            let tx = (fx - x0 as f32).clamp(0.0, 1.0);
            let v00 = half[y0 * hw + x0];
            let v10 = half[y0 * hw + x1];
            let v01 = half[y1 * hw + x0];
            let v11 = half[y1 * hw + x1];
            let v0 = v00 + (v10 - v00) * tx;
            let v1 = v01 + (v11 - v01) * tx;
            out[y * w + x] = v0 + (v1 - v0) * ty;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lcg(state: &mut u32) -> f64 {
        *state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        f64::from(*state >> 8) / f64::from(1u32 << 24)
    }

    #[test]
    fn monotone_curve_never_inverts_random_points() {
        let mut state = 1u32;
        let mut pts = Vec::new();
        for _ in 0..12 {
            let x = lcg(&mut state);
            let y = lcg(&mut state);
            pts.push((x, y));
        }
        let curve = MonotoneCurve::from_points(&pts);
        let mut prev = curve.eval(0.0);
        for i in 1..256 {
            let x = f64::from(i) / 255.0;
            let y = curve.eval(x);
            assert!(y + 1.0e-6 >= prev, "decreased at {x}: {y} < {prev}");
            prev = y;
        }
    }

    #[test]
    fn monotone_curve_is_identity_and_passes_through_knots() {
        let mut id = Vec::new();
        for i in 0..8 {
            let t = f64::from(i) / 7.0;
            id.push((t, t));
        }
        let curve = MonotoneCurve::from_points(&id);
        for i in 0..64 {
            let x = f64::from(i) / 63.0;
            let y = curve.eval(x);
            assert!((y - x).abs() < 1.0e-4, "identity {x} -> {y}");
        }
        let knots = [(0.0, 0.0), (0.2, 0.1), (0.5, 0.5), (0.8, 0.9), (1.0, 1.0)];
        let curve = MonotoneCurve::from_points(&knots);
        for (x, y) in knots {
            let got = curve.eval(x);
            assert!((got - y).abs() < 1.0e-4, "knot {x} -> {got}, want {y}");
        }
    }

    #[test]
    fn defaults_leave_the_pixel_unchanged() {
        let grade = ColorGrade::default();
        let samples = [
            [0.0, 0.0, 0.0],
            [0.2, 0.4, 0.6],
            [1.0, 1.0, 1.0],
            [0.0, 1.0, 0.3],
            [0.05, 0.5, 0.95],
        ];
        for s in samples {
            let o = apply_display(&grade, s);
            for (got, want) in o.iter().zip(s) {
                assert!((got - want).abs() < 1.0e-5, "{s:?} -> {o:?}");
            }
        }
        assert!(grade.photo.global_is_identity());
        assert!(grade.photo.local_is_identity());
    }

    #[test]
    fn lift_gamma_gain_matches_the_formula() {
        let grade = ColorGrade {
            lift: [0.1, 0.0, -0.05],
            gamma: [0.8, 1.2, 1.0],
            gain: [1.1, 0.9, 1.0],
            ..ColorGrade::default()
        };
        let x = [0.3, 0.5, 0.7];
        let o = apply_display(&grade, x);
        for i in 0..3 {
            let y = grade.gain[i] * (x[i] + grade.lift[i] * (1.0 - x[i]));
            let expect = y.powf(1.0 / grade.gamma[i]);
            assert!((o[i] - expect).abs() < 1.0e-5, "channel {i}: {o:?} vs {expect}");
        }
    }

    #[test]
    fn parametric_darks_match_the_known_sample() {
        let photo = PhotographicGrade {
            curve_darks: 60.0,
            ..PhotographicGrade::default()
        };
        let y = sample_curve(&photo, GradeCurve::Parametric, 0.51);
        assert!((y - 0.5619).abs() < 0.01, "{y}");
        let grade = ColorGrade {
            photo,
            ..ColorGrade::default()
        };
        let out = apply_display(&grade, [0.51, 0.51, 0.51]);
        assert!((out[0] - y).abs() < 1.0e-4, "{out:?} vs {y}");
    }

    #[test]
    fn whites_raise_the_shoulder_and_blacks_raise_the_toe() {
        let whites = PhotographicGrade {
            whites: 100.0,
            ..PhotographicGrade::default()
        };
        let grade = ColorGrade {
            photo: whites,
            ..ColorGrade::default()
        };
        let hi = apply_display(&grade, [0.9, 0.9, 0.9]);
        let lo = apply_display(&grade, [0.1, 0.1, 0.1]);
        assert!(hi[0] > 0.95, "{hi:?}");
        assert!((lo[0] - 0.1).abs() < 1.0e-3, "{lo:?}");
        let blacks = PhotographicGrade {
            blacks: 100.0,
            ..PhotographicGrade::default()
        };
        let grade = ColorGrade {
            photo: blacks,
            ..ColorGrade::default()
        };
        let toe = apply_display(&grade, [0.1, 0.1, 0.1]);
        let shoulder = apply_display(&grade, [0.9, 0.9, 0.9]);
        assert!(toe[0] > 0.2, "{toe:?}");
        assert!((shoulder[0] - 0.9).abs() < 1.0e-3, "{shoulder:?}");
    }

    #[test]
    fn hue_mixer_moves_only_its_band() {
        let mut photo = PhotographicGrade::default();
        photo.mixer_hue[0] = 100.0;
        let grade = ColorGrade {
            photo,
            ..ColorGrade::default()
        };
        let red_in = [1.0f32, 0.0, 0.0];
        let cyan_in = [0.0f32, 1.0, 1.0];
        let red_h = oklab_to_lch(linear_srgb_to_oklab(red_in))[2];
        let cyan_h = oklab_to_lch(linear_srgb_to_oklab(cyan_in))[2];
        let red_out = apply_display(&grade, red_in);
        let cyan_out = apply_display(&grade, cyan_in);
        let red_h2 = oklab_to_lch(linear_srgb_to_oklab(red_out.map(srgb_to_linear)))[2];
        let cyan_h2 = oklab_to_lch(linear_srgb_to_oklab(cyan_out.map(srgb_to_linear)))[2];
        let red_d = wrap_angle(red_h2 - red_h).abs();
        let cyan_d = wrap_angle(cyan_h2 - cyan_h).abs();
        assert!(red_d > 0.2, "red hue moved {red_d}");
        assert!(cyan_d < 0.02, "cyan hue moved {cyan_d}");
    }

    #[test]
    fn shadow_wheel_moves_shadows_not_highlights() {
        let photo = PhotographicGrade {
            wheel_shadows: [0.0, 100.0, 0.0],
            ..PhotographicGrade::default()
        };
        let grade = ColorGrade {
            photo,
            ..ColorGrade::default()
        };
        let dark = apply_display(&grade, [0.05, 0.05, 0.05]);
        let bright = apply_display(&grade, [0.95, 0.95, 0.95]);
        let dark_lab = linear_srgb_to_oklab(dark.map(srgb_to_linear));
        let bright_lab = linear_srgb_to_oklab(bright.map(srgb_to_linear));
        let dark_in = linear_srgb_to_oklab([0.05, 0.05, 0.05].map(srgb_to_linear));
        let bright_in = linear_srgb_to_oklab([0.95, 0.95, 0.95].map(srgb_to_linear));
        // A full red push at OkLab L 0.16 leaves the sRGB gamut (linear green goes negative);
        // after the display clamp the reachable a shift is about 0.11.
        let dark_d = dark_lab[1] - dark_in[1];
        let bright_d = (bright_lab[1] - bright_in[1]).abs();
        assert!(dark_d > 0.08, "dark a {dark_lab:?} vs {dark_in:?}");
        assert!(bright_d < 0.02, "bright a {bright_lab:?}");
        assert!(dark_d > bright_d * 10.0, "dark {dark_d} bright {bright_d}");
    }

    #[test]
    fn baked_lut_matches_apply_display() {
        let photo = PhotographicGrade {
            curve_darks: 40.0,
            vibrance: 30.0,
            whites: 20.0,
            ..PhotographicGrade::default()
        };
        let grade = ColorGrade {
            photo,
            ..ColorGrade::default()
        };
        let lut = bake_grade_lut(&grade, None);
        let c = [0.25, 0.5, 0.75];
        let idx = |ch: f32| (ch * (GRADE_LUT_EDGE - 1) as f32).round() as usize;
        let n = GRADE_LUT_EDGE as usize;
        let r = idx(c[0]);
        let g = idx(c[1]);
        let b = idx(c[2]);
        let baked = lut.data()[r + g * n + b * n * n];
        let direct = apply_display(&grade, c);
        for (b, d) in baked.iter().zip(direct) {
            assert!((b - d).abs() < 1.0e-4, "{baked:?} vs {direct:?}");
        }
    }

    #[test]
    fn oklab_roundtrip_on_primaries() {
        for rgb in [[0.2, 0.4, 0.6], [1.0, 0.0, 0.0], [0.0, 1.0, 1.0], [0.5, 0.5, 0.5]] {
            let back = oklab_to_linear_srgb(linear_srgb_to_oklab(rgb));
            for (b, c) in back.iter().zip(rgb) {
                assert!((b - c).abs() < 1.0e-4, "{rgb:?} -> {back:?}");
            }
        }
    }

    #[test]
    fn local_highlights_recover_a_blown_gradient_without_a_halo() {
        let w = 64usize;
        let h = 32usize;
        let mut img = vec![[0.0f32; 3]; w * h];
        for y in 0..h {
            for x in 0..w {
                let v = if x < 32 {
                    0.02
                } else {
                    let t = (x - 32) as f32 / (w - 1 - 32) as f32;
                    2.0 + t * 6.0
                };
                img[y * w + x] = [v, v, v];
            }
        }
        let original = img.clone();
        let photo = PhotographicGrade {
            local_highlights: -100.0,
            ..PhotographicGrade::default()
        };
        apply_local_tone(&mut img, w, h, &photo);

        for y in 0..h {
            for x in 0..8 {
                let a = original[y * w + x][0];
                let b = img[y * w + x][0];
                assert!(
                    (b - a).abs() <= a * 0.02 + 1.0e-4,
                    "far dark ({x},{y}) {a} -> {b}"
                );
            }
            for x in 0..32 {
                let a = original[y * w + x][0];
                let b = img[y * w + x][0];
                assert!(b <= a * 1.15 + 1.0e-4, "halo at ({x},{y}) {a} -> {b}");
            }
        }
        let old_max = original.iter().map(|p| p[0]).fold(0.0f32, f32::max);
        let new_max = img.iter().map(|p| p[0]).fold(0.0f32, f32::max);
        assert!(new_max < old_max * 0.7, "peak {old_max} -> {new_max}");

        let ratio = |x0: usize, x1: usize| {
            let mut s = 0.0f32;
            let mut n = 0.0f32;
            for y in 0..h {
                for x in x0..x1 {
                    let a = original[y * w + x][0];
                    s += img[y * w + x][0] / a;
                    n += 1.0;
                }
            }
            s / n
        };
        let edge = ratio(32, 36);
        let far = ratio(56, 64);
        assert!(edge > far * 0.75, "edge ratio {edge} far ratio {far}");
        for y in 0..h {
            for x in 48..w - 1 {
                assert!(
                    img[y * w + x + 1][0] + 1.0e-3 >= img[y * w + x][0],
                    "bright run inverted at x {x}"
                );
            }
        }
    }

    #[test]
    fn local_tone_zero_is_a_copy() {
        let mut img = vec![[0.2, 1.5, 0.05], [4.0, 4.0, 4.0]];
        let before = img.clone();
        apply_local_tone(&mut img, 2, 1, &PhotographicGrade::default());
        assert_eq!(img, before);
    }

    #[test]
    fn get_curve_samples_the_master_spline() {
        let photo = PhotographicGrade {
            curve_master: [0.0, 0.05, 0.2, 0.45, 0.7, 0.85, 0.95, 1.0],
            ..PhotographicGrade::default()
        };
        let y = sample_curve(&photo, GradeCurve::Master, 3.0 / 7.0);
        assert!((y - 0.45).abs() < 1.0e-4, "{y}");
    }
}
