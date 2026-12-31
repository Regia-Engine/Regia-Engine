// SPDX-License-Identifier: MPL-2.0

//! Analytic ground displacement: travelling and ring waves summed into one field (spec 142 § 4.3).
//!
//! A [`DisplacementWave`] raises the ground round a centre for a while; a [`DisplacementField`] is the
//! waves acting on one tick, summed in the order they were made so every peer adds the same floats in
//! the same order. Every wave is a pure function of its keys and the tick in plain `f32` (`+ - * /` and
//! the IEEE square root, all correctly rounded), so the field is Strict.
//!
//! Two kinds of wave share the type:
//!
//! - **Ring** (`dir: None`): a crest runs out from `centre`, from `start_offset` to `radius` over
//!   `ramp_up + ramp_down` seconds, while its height rises linearly to `max_height` over `ramp_up` and
//!   falls linearly to 0 over `ramp_down`. Across the crest line the ground follows the [`WaveProfile`]
//!   over `half_width` metres each side.
//! - **Front** (`dir: Some(d)`): a round mound `radius` round its centre, which starts at `centre` and runs
//!   along the unit direction `d` at `speed` m/s for `life` seconds. Its strength rises at
//!   `1 / ramp_up` a second (capped at 1) and, once less than `ramp_down` of the life is left, falls at
//!   `1 / ramp_down` a second from where it got to. A cut front ([`FrontCut`]) moves nothing behind
//!   `centre` and fades in over `start_fade` metres ahead of it; an uncut one is round on every side.
//!
//! The profiles are a family: a smooth bell, the Hann window in either of its two textbook forms, or a
//! game's own function ([`ProfileFn`]), each with its exact operation order in its docs.
//!
//! A [`WaveIndex`] buckets the waves by the cells they can reach on the field's tick and the one before,
//! so a query sums only the near ones. A wave left out of a cell is exactly `+0.0` there, and adding
//! `+0.0` to a sum that started at `+0.0` changes no bit, so the indexed sum equals the full sum bit for
//! bit (tested).
//!
//! [`GradientNoise1d`] is one-dimensional gradient noise (Perlin's construction) over a permutation table,
//! a gradient mapping, a fade curve and an amplitude the caller passes in, for a ground shake or any other
//! jitter; [`Noise1d`] lets a game plug in its own. [`gradient_noise_1d`] is Regia's choice of those
//! parameters.

use std::sync::Arc;

use crate::det_math::{DetMath, PortableTrig};
use crate::float::{det_max, det_min};
use crate::geom::TerrainHeight;
use crate::hash::{Mix, StateHash};
use crate::state::{DetReader, DetState, DetStateError, DetWriter};

/// `x` limited to `[lo, hi]` with two IEEE comparisons, std's own `f32::clamp` body.
#[inline]
const fn clamp_keep_sign(x: f32, lo: f32, hi: f32) -> f32 {
    let mut r = x;
    if r < lo {
        r = lo;
    }
    if r > hi {
        r = hi;
    }
    r
}

/// `v > 0`, and false for NaN.
#[inline]
fn positive(v: f32) -> bool {
    v > 0.0
}

/// The ground's shape across a wave, a function of the distance `u` (in half widths across a ring's crest
/// line, in radii from a front's centre). Every profile is 0 for `|u| >= 1` and for a NaN `u`; inside, its
/// value `p` is used as `p` when `p > 0`, else as `+0.0` (so no wave is ever negative or `-0.0`, which the
/// wave index relies on).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum WaveProfile {
    /// `s * s` with `s = 1 - u * u`: smooth, 1 at 0. A front cuts behind its start point and fades in
    /// over [`DisplacementWave::start_fade`] (under [`FrontCut::ByProfile`]).
    #[default]
    Bell,
    /// The Hann window as a raised cosine: `0.5 + 0.5 * cos(π * |u|)`, the product `π * |u|` and the
    /// cosine in `f32` (`det_math`'s portable cosine). 1 at 0, half at a half. A front is round on every
    /// side (under [`FrontCut::ByProfile`]).
    RaisedCosine,
    /// The Hann window as a squared cosine: `c * c` with `c = cos((π / 2) * |u|)`, `π / 2` the `f32`
    /// constant and the product and cosine in `f32`. The same curve as [`WaveProfile::RaisedCosine`],
    /// rounded differently. Round fronts (under [`FrontCut::ByProfile`]).
    CosineSquared,
    /// A game's own profile, called only for `|u| < 1`. Round fronts (under [`FrontCut::ByProfile`]).
    Custom(ProfileFn),
}

/// A game's own wave profile ([`WaveProfile::Custom`]): `|u| < 1` in, the height share out. It must follow
/// the Strict rules (`+ - * /`, comparisons, the `det_math` provider) to stay deterministic.
#[derive(Clone, Copy)]
pub struct ProfileFn(pub fn(f32) -> f32);

impl PartialEq for ProfileFn {
    fn eq(&self, other: &Self) -> bool {
        core::ptr::fn_addr_eq(self.0, other.0)
    }
}

impl Eq for ProfileFn {}

impl core::hash::Hash for ProfileFn {
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        (self.0 as *const ()).hash(state);
    }
}

impl core::fmt::Debug for ProfileFn {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("ProfileFn").field(&(self.0 as *const ())).finish()
    }
}

/// Whether a front moves the ground behind its start point.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum FrontCut {
    /// Cut under [`WaveProfile::Bell`], round under every other profile.
    #[default]
    ByProfile,
    /// Nothing at or behind the start point moves (`along <= 0`), and the mound fades in over
    /// [`DisplacementWave::start_fade`].
    Cut,
    /// Round on every side, no fade.
    Round,
}

/// One wave of a [`DisplacementField`] (module docs). Times are seconds, distances metres.
///
/// The default is neutral: every key 0 and a ring, so the wave moves no ground. A wave's keys are plain
/// data; a game fills them from its own content.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DisplacementWave {
    /// World `(x, z)` of the centre: a ring's middle, or the point a front starts from.
    pub centre: [f32; 2],
    /// The tick the wave starts on (age 0).
    pub start_tick: u64,
    /// A front's unit direction `(x, z)`; `None` for a ring.
    pub dir: Option<[f32; 2]>,
    /// How fast a front's centre runs, m/s. Rings ignore it (their crest speed comes from the ramps).
    pub speed: f32,
    /// A ring's final crest distance from the centre; a front's mound radius.
    pub radius: f32,
    /// The crest's height at full strength.
    pub max_height: f32,
    /// Seconds the strength takes to rise from 0 to 1.
    pub ramp_up: f32,
    /// Seconds the strength takes to fall from 1 to 0.
    pub ramp_down: f32,
    /// A ring's crest distance from the centre at age 0. Fronts ignore it.
    pub start_offset: f32,
    /// Seconds a front lives. Rings ignore it (they live `ramp_up + ramp_down`).
    pub life: f32,
    /// Half the width of a ring's crest band. Fronts ignore it.
    pub half_width: f32,
    /// Metres ahead of its start over which a [`WaveProfile::Bell`] front fades in (`3t² - 2t³`); 0 for
    /// no fade.
    pub start_fade: f32,
    /// The shape across the wave.
    pub profile: WaveProfile,
    /// Whether a front is cut behind its start. Rings ignore it.
    pub front_cut: FrontCut,
}

/// `(1 - u²)²` for `|u| < 1`, else 0 (and 0 for NaN): smooth, 1 at 0.
fn bell(u: f32) -> f32 {
    if u.is_nan() || u.abs() >= 1.0 {
        return 0.0;
    }
    let s = 1.0 - u * u;
    s * s
}

/// 0 at and behind a front's start, rising smoothly (`3t² - 2t³`) to 1 at `fade` metres ahead of it.
fn start_fade(along: f32, fade: f32) -> f32 {
    let t = clamp_keep_sign(along / fade, 0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

impl WaveProfile {
    /// The profile at `u` (the type's docs).
    #[must_use]
    pub fn shape(self, u: f32) -> f32 {
        if u.is_nan() || u.abs() >= 1.0 {
            return 0.0;
        }
        let v = match self {
            WaveProfile::Bell => return bell(u),
            WaveProfile::RaisedCosine => {
                0.5 + 0.5 * DetMath::cos(&PortableTrig, core::f32::consts::PI * u.abs())
            }
            WaveProfile::CosineSquared => {
                let c = DetMath::cos(&PortableTrig, core::f32::consts::FRAC_PI_2 * u.abs());
                c * c
            }
            WaveProfile::Custom(f) => (f.0)(u),
        };
        if v > 0.0 { v } else { 0.0 }
    }

    /// Whether a front under this profile is cut behind its start by [`FrontCut::ByProfile`].
    fn cuts(self) -> bool {
        matches!(self, WaveProfile::Bell)
    }
}

impl DisplacementWave {
    /// A ring's lifetime: `ramp_up + ramp_down`.
    #[must_use]
    pub fn duration(&self) -> f32 {
        self.ramp_up + self.ramp_down
    }

    /// [`DisplacementWave::duration`] in whole ticks of a `tick_hz` clock, rounded up.
    #[must_use]
    pub fn duration_ticks(&self, tick_hz: u32) -> u64 {
        clamp_keep_sign((self.duration() * tick_hz as f32).ceil(), 0.0, 1.0e9) as u64
    }

    /// A ring's crest distance from the centre at `age`: from `start_offset` to `radius` at a constant
    /// speed over the ring's life.
    #[must_use]
    pub fn ring_front(&self, age: f32) -> f32 {
        let life = self.duration();
        if !positive(life) {
            return self.radius;
        }
        let k = clamp_keep_sign(age / life, 0.0, 1.0);
        self.start_offset + (self.radius - self.start_offset) * k
    }

    /// A ring's crest height at `age`: up in a straight line over `ramp_up`, down over `ramp_down`, 0
    /// before and after.
    #[must_use]
    pub fn ring_amplitude(&self, age: f32) -> f32 {
        if !positive(age) || !positive(self.max_height) {
            return 0.0;
        }
        if age < self.ramp_up {
            return self.max_height * age / self.ramp_up;
        }
        let down = age - self.ramp_up;
        if down < self.ramp_down {
            self.max_height * (self.ramp_down - down) / self.ramp_down
        } else {
            0.0
        }
    }

    /// A ring's crest speed, m/s.
    #[must_use]
    pub fn ring_speed(&self) -> f32 {
        let life = self.duration();
        if life > 0.0 {
            (self.radius - self.start_offset) / life
        } else {
            0.0
        }
    }

    /// How far from the centre a ring can move the ground at all: `radius + half_width`.
    #[must_use]
    pub fn ring_reach(&self) -> f32 {
        self.radius + self.half_width
    }

    /// A ring's rise at `d` metres from the centre at `age`: the crest height times the profile of the
    /// distance from the crest line in half widths.
    #[must_use]
    pub fn ring_displacement(&self, d: f32, age: f32) -> f32 {
        let a = self.ring_amplitude(age);
        if a <= 0.0 {
            return 0.0;
        }
        a * self.profile.shape((d - self.ring_front(age)) / self.half_width)
    }

    /// A front's strength at `age`, 0 to 1 (module docs); 0 before the start and from the end of its
    /// life.
    #[must_use]
    pub fn front_strength(&self, age: f32) -> f32 {
        if !positive(age) || !positive(self.life - age) {
            return 0.0;
        }
        let rise = |t: f32| {
            if positive(self.ramp_up) {
                det_min(t / self.ramp_up, 1.0)
            } else {
                1.0
            }
        };
        let turn = self.life - self.ramp_down;
        let strength = if age <= turn || turn.is_nan() {
            rise(age)
        } else if positive(self.ramp_down) {
            rise(det_max(turn, 0.0)) - (age - det_max(turn, 0.0)) / self.ramp_down
        } else {
            0.0
        };
        if strength.is_nan() {
            0.0
        } else {
            clamp_keep_sign(strength, 0.0, 1.0)
        }
    }

    /// A front's crest height at `age`: `max_height` times [`DisplacementWave::front_strength`].
    #[must_use]
    pub fn front_amplitude(&self, age: f32) -> f32 {
        if !positive(self.max_height) {
            return 0.0;
        }
        self.max_height * self.front_strength(age)
    }

    /// A front's rise at `(rx, rz)` metres from its start at `age`, along unit direction `d`.
    fn front_displacement(&self, d: [f32; 2], rx: f32, rz: f32, age: f32) -> f32 {
        let a = self.front_amplitude(age);
        if a <= 0.0 || !positive(self.radius) {
            return 0.0;
        }
        let cut = match self.front_cut {
            FrontCut::ByProfile => self.profile.cuts(),
            FrontCut::Cut => true,
            FrontCut::Round => false,
        };
        let along = rx * d[0] + rz * d[1];
        if cut && (along.is_nan() || along <= 0.0) {
            return 0.0;
        }
        let across = rz * d[0] - rx * d[1];
        let ahead = along - self.speed * age;
        let d2 = ahead * ahead + across * across;
        if d2.is_nan() || d2 >= self.radius * self.radius {
            return 0.0;
        }
        let v = a * self.profile.shape(DetMath::sqrt(&PortableTrig, d2) / self.radius);
        if cut {
            v * start_fade(along, self.start_fade)
        } else {
            v
        }
    }

    /// How far from its start a front can move the ground over its life.
    fn front_reach(&self) -> f32 {
        let run = self.speed * self.life;
        let run = if run.is_finite() { det_max(run, 0.0) } else { 0.0 };
        run + det_max(self.radius, 0.0)
    }

    /// Seconds since the start at `tick` on a clock of tick length `dt` (negative before it).
    #[must_use]
    pub fn age(&self, tick: u64, dt: f32) -> f32 {
        let ticks = tick as i64 - self.start_tick as i64;
        ticks as f32 * dt
    }

    /// [`DisplacementWave::age`] at a fractional tick `t` (a time between two ticks, where a client
    /// draws); the same number on a whole tick.
    #[must_use]
    pub fn age_at(&self, t: f64, dt: f32) -> f32 {
        ((t - self.start_tick as f64) as f32) * dt
    }

    /// Whether the wave still moves the ground at `tick`, or did on the tick before (a reader of the
    /// ground's speed takes the two), on a `tick_hz` clock.
    #[must_use]
    pub fn alive(&self, tick: u64, tick_hz: u32) -> bool {
        if self.dir.is_some() {
            let hz = tick_hz.max(1);
            let dt = 1.0 / hz as f32;
            return self.age(tick, dt) < self.life + dt;
        }
        tick <= self
            .start_tick
            .saturating_add(self.duration_ticks(tick_hz.max(1)))
            .saturating_add(1)
    }

    /// How far from its centre this wave can move the ground at all.
    #[must_use]
    pub fn reach(&self) -> f32 {
        match self.dir {
            Some(_) => self.front_reach(),
            None => self.ring_reach(),
        }
    }

    /// This wave's rise at world `(x, z)` at `tick` on a clock of tick length `dt`.
    #[must_use]
    pub fn displacement(&self, x: f32, z: f32, tick: u64, dt: f32) -> f32 {
        self.displacement_at_age(x, z, self.age(tick, dt))
    }

    /// This wave's rise at world `(x, z)` `age` seconds after its start: what
    /// [`DisplacementWave::displacement`] gives on a tick, for any time between ticks too.
    #[must_use]
    pub fn displacement_at_age(&self, x: f32, z: f32, age: f32) -> f32 {
        let (dx, dz) = (x - self.centre[0], z - self.centre[1]);
        if let Some(d) = self.dir {
            return self.front_displacement(d, dx, dz, age);
        }
        let d2 = dx * dx + dz * dz;
        let reach = self.ring_reach();
        if d2.is_nan() || d2 >= reach * reach {
            return 0.0;
        }
        self.ring_displacement(DetMath::sqrt(&PortableTrig, d2), age)
    }

    /// Whether `(x, z)` is within `margin` metres of the ground this wave can move.
    #[must_use]
    pub fn covers(&self, x: f32, z: f32, margin: f32) -> bool {
        let (dx, dz) = (x - self.centre[0], z - self.centre[1]);
        let r = self.reach() + margin;
        dx * dx + dz * dz < r * r
    }

    /// A box outside which [`DisplacementWave::displacement`] is exactly `+0.0` at `tick`. Ample: the
    /// round area the wave's own tests let through, widened by half a metre and a thousandth of the
    /// distances involved, against the rounding of those tests (a few units in the last place).
    fn reach_box(&self, tick: u64, dt: f32) -> Reach {
        let age = self.age(tick, dt);
        let (r, cx, cz, run) = match self.dir {
            None => {
                // The ring's own test: `d2 >= reach * reach`, or a crest with no height, is 0.
                if self.ring_amplitude(age) <= 0.0 {
                    return Reach::Nowhere;
                }
                (
                    f64::from(self.ring_reach()).abs(),
                    f64::from(self.centre[0]),
                    f64::from(self.centre[1]),
                    0.0,
                )
            }
            Some(d) => {
                // The front's: no height or no radius is 0; otherwise only within `radius` of the centre,
                // which has run `speed * age` along the unit direction from the start.
                if self.front_amplitude(age) <= 0.0 || !positive(self.radius) {
                    return Reach::Nowhere;
                }
                let (dx, dz) = (f64::from(d[0]), f64::from(d[1]));
                if !((dx * dx + dz * dz) - 1.0).abs().lt(&1e-4) {
                    return Reach::Unknown;
                }
                let run = f64::from(self.speed) * f64::from(age);
                (
                    f64::from(self.radius),
                    f64::from(self.centre[0]) + dx * run,
                    f64::from(self.centre[1]) + dz * run,
                    run,
                )
            }
        };
        let m =
            0.5 + 1e-3 * (r + run.abs() + f64::from(self.centre[0]).abs() + f64::from(self.centre[1]).abs());
        let b = [cx - r - m, cz - r - m, cx + r + m, cz + r + m].map(|v| v as f32);
        if b.iter().all(|v| v.is_finite()) {
            Reach::Within(b)
        } else {
            Reach::Unknown
        }
    }
}

/// Where a wave can move the ground on one tick ([`DisplacementWave::reach_box`]).
enum Reach {
    /// Nowhere: its height is 0 on that tick.
    Nowhere,
    /// Only inside the box `[x0, x1] x [z0, z1]`.
    Within([f32; 4]),
    /// Not bounded (a value that is not a finite number).
    Unknown,
}

/// Cells per side of a [`WaveIndex`] at most.
const INDEX_CELLS: f32 = 64.0;
/// Its narrowest cell, metres.
const INDEX_CELL_MIN: f32 = 16.0;

/// Which waves of a [`DisplacementField`] can move the ground in each cell of a grid over them, on the
/// field's tick and the tick before (the two [`DisplacementField::rise_rate`] reads), as a compressed
/// sparse row table. A derived cache, never hashed or saved. A wave left out of a cell is exactly `+0.0`
/// at every point of it on both ticks; no wave is ever negative or `-0.0`, so a sum that starts at `+0.0`
/// never is either, and adding `+0.0` to it changes no bit. The cell's waves, summed in the field's
/// order, are therefore to the bit the sum of all of them.
#[derive(Clone, PartialEq)]
pub struct WaveIndex {
    ticks: [u64; 2],
    x0: f32,
    z0: f32,
    cell: f32,
    nx: usize,
    nz: usize,
    /// Cell `c`'s waves are `items[start[c]..start[c + 1]]`, ascending.
    start: Vec<u32>,
    items: Vec<u32>,
}

impl core::fmt::Debug for WaveIndex {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("WaveIndex")
            .field("cells", &(self.nx, self.nz))
            .field("items", &self.items.len())
            .finish()
    }
}

impl WaveIndex {
    /// The index of `waves` for `tick`; `None` when a wave cannot be bounded.
    fn build(tick: u64, dt: f32, waves: &[DisplacementWave]) -> Option<WaveIndex> {
        let ticks = [tick, tick.saturating_sub(1)];
        let mut boxes: Vec<Option<[f32; 4]>> = Vec::with_capacity(waves.len());
        for w in waves {
            let mut b: Option<[f32; 4]> = None;
            for t in ticks {
                match w.reach_box(t, dt) {
                    Reach::Nowhere => {}
                    Reach::Unknown => return None,
                    Reach::Within(r) => {
                        b = Some(b.map_or(r, |o| {
                            [
                                det_min(o[0], r[0]),
                                det_min(o[1], r[1]),
                                det_max(o[2], r[2]),
                                det_max(o[3], r[3]),
                            ]
                        }));
                    }
                }
            }
            boxes.push(b);
        }
        let mut ext = [f32::MAX, f32::MAX, f32::MIN, f32::MIN];
        for b in boxes.iter().flatten() {
            ext = [
                det_min(ext[0], b[0]),
                det_min(ext[1], b[1]),
                det_max(ext[2], b[2]),
                det_max(ext[3], b[3]),
            ];
        }
        let mut index = WaveIndex {
            ticks,
            x0: ext[0],
            z0: ext[1],
            cell: INDEX_CELL_MIN,
            nx: 0,
            nz: 0,
            start: vec![0],
            items: Vec::new(),
        };
        if ext[0] > ext[2] {
            // No wave moves the ground on either tick.
            return Some(index);
        }
        index.cell = det_max(
            det_max(ext[2] - ext[0], ext[3] - ext[1]) / INDEX_CELLS,
            INDEX_CELL_MIN,
        );
        if !index.cell.is_finite() {
            return None;
        }
        // Every cell of a box's corners: `cell_of` rounds monotonically, so every point of the box falls
        // in a cell between them, and the grid ends with the last box.
        index.nx = index.cell_of(ext[2], index.x0)? + 1;
        index.nz = index.cell_of(ext[3], index.z0)? + 1;
        let spans: Vec<Option<[usize; 4]>> = boxes
            .iter()
            .map(|b| {
                b.map(|b| {
                    let c = |v, o, n: usize| index.cell_of(v, o).unwrap_or(0).min(n - 1);
                    [
                        c(b[0], index.x0, index.nx),
                        c(b[1], index.z0, index.nz),
                        c(b[2], index.x0, index.nx),
                        c(b[3], index.z0, index.nz),
                    ]
                })
            })
            .collect();
        let mut count = vec![0u32; index.nx * index.nz + 1];
        for s in spans.iter().flatten() {
            for cz in s[1]..=s[3] {
                for cx in s[0]..=s[2] {
                    count[cz * index.nx + cx + 1] += 1;
                }
            }
        }
        for c in 1..count.len() {
            count[c] += count[c - 1];
        }
        let mut items = vec![0u32; *count.last().unwrap_or(&0) as usize];
        let mut fill = count.clone();
        for (i, s) in spans.iter().enumerate() {
            let Some(s) = s else { continue };
            for cz in s[1]..=s[3] {
                for cx in s[0]..=s[2] {
                    let c = cz * index.nx + cx;
                    items[fill[c] as usize] = i as u32;
                    fill[c] += 1;
                }
            }
        }
        index.start = count;
        index.items = items;
        Some(index)
    }

    /// The cell coordinate of `v` from origin `o`; `None` before the origin or for no number.
    fn cell_of(&self, v: f32, o: f32) -> Option<usize> {
        let k = (v - o) / self.cell;
        (0.0..1.0e6).contains(&k).then_some(k as usize)
    }

    /// The waves that can move the ground at `(x, z)`, ascending; `None` for a point that is not a
    /// number.
    #[must_use]
    pub fn at(&self, x: f32, z: f32) -> Option<&[u32]> {
        if !(x.is_finite() && z.is_finite()) {
            return None;
        }
        // Before or past the grid is outside every box: no wave.
        let (Some(cx), Some(cz)) = (self.cell_of(x, self.x0), self.cell_of(z, self.z0)) else {
            return Some(&[]);
        };
        if cx >= self.nx || cz >= self.nz {
            return Some(&[]);
        }
        let c = cz * self.nx + cx;
        Some(&self.items[self.start[c] as usize..self.start[c + 1] as usize])
    }

    /// The two ticks the index covers: the field's and the one before.
    #[must_use]
    pub fn ticks(&self) -> [u64; 2] {
        self.ticks
    }
}

/// The waves acting on the ground during one tick (module docs). Cloning shares the waves and the
/// index.
#[derive(Clone, Debug, PartialEq)]
pub struct DisplacementField {
    tick: u64,
    tick_hz: u32,
    dt: f32,
    waves: Arc<[DisplacementWave]>,
    index: Option<Arc<WaveIndex>>,
}

impl DisplacementField {
    /// The field of `waves` (oldest first: the order they are summed in) on `tick` of a `tick_hz` clock
    /// (a `tick_hz` of 0 is taken as 1). Builds the [`WaveIndex`].
    #[must_use]
    pub fn new(tick: u64, tick_hz: u32, waves: impl Into<Arc<[DisplacementWave]>>) -> Self {
        let tick_hz = tick_hz.max(1);
        let dt = 1.0 / tick_hz as f32;
        let waves = waves.into();
        let index = WaveIndex::build(tick, dt, &waves).map(Arc::new);
        DisplacementField {
            tick,
            tick_hz,
            dt,
            waves,
            index,
        }
    }

    /// The tick the field is for.
    #[must_use]
    pub fn tick(&self) -> u64 {
        self.tick
    }

    /// The clock rate, ticks per second.
    #[must_use]
    pub fn tick_hz(&self) -> u32 {
        self.tick_hz
    }

    /// Seconds per tick, `1 / tick_hz`.
    #[must_use]
    pub fn dt(&self) -> f32 {
        self.dt
    }

    /// The waves, in summing order.
    #[must_use]
    pub fn waves(&self) -> &[DisplacementWave] {
        &self.waves
    }

    /// The wave index; `None` when a wave cannot be bounded (every query then sums every wave).
    #[must_use]
    pub fn index(&self) -> Option<&WaveIndex> {
        self.index.as_deref()
    }

    /// The summed rise of the ground at `(x, z)` on this tick, metres.
    #[must_use]
    pub fn displacement(&self, x: f32, z: f32) -> f32 {
        self.displacement_at(x, z, self.tick)
    }

    /// The summed rise at `(x, z)` on `tick`: only the waves the index lists at the point when it covers
    /// `tick` (the field's tick and the one before), else every wave; the same bits either way.
    #[must_use]
    pub fn displacement_at(&self, x: f32, z: f32, tick: u64) -> f32 {
        let near = self
            .index
            .as_deref()
            .filter(|ix| ix.ticks.contains(&tick))
            .and_then(|ix| ix.at(x, z));
        let Some(near) = near else {
            return self.displacement_unindexed(x, z, tick);
        };
        let mut h = 0.0f32;
        for &i in near {
            h += self.waves[i as usize].displacement(x, z, tick, self.dt);
        }
        h
    }

    /// [`DisplacementField::displacement_at`] summed over every wave, without the index.
    #[must_use]
    pub fn displacement_unindexed(&self, x: f32, z: f32, tick: u64) -> f32 {
        let mut h = 0.0f32;
        for w in self.waves.iter() {
            h += w.displacement(x, z, tick, self.dt);
        }
        h
    }

    /// How fast the ground at `(x, z)` rises on this tick, m/s: this tick's displacement less the last
    /// tick's, over one tick.
    #[must_use]
    pub fn rise_rate(&self, x: f32, z: f32) -> f32 {
        let before = self.tick.saturating_sub(1);
        (self.displacement_at(x, z, self.tick) - self.displacement_at(x, z, before)) / self.dt
    }

    /// The slope of the waves alone at `(x, z)`, `(d/dx, d/dz)`, by central differences `step` metres
    /// apart.
    #[must_use]
    pub fn gradient(&self, x: f32, z: f32, step: f32) -> [f32; 2] {
        let gx = (self.displacement(x + step, z) - self.displacement(x - step, z)) / (2.0 * step);
        let gz = (self.displacement(x, z + step) - self.displacement(x, z - step)) / (2.0 * step);
        [gx, gz]
    }

    /// Whether any wave can move the ground within `margin` metres of `(x, z)`.
    #[must_use]
    pub fn covers(&self, x: f32, z: f32, margin: f32) -> bool {
        self.waves.iter().any(|w| w.covers(x, z, margin))
    }
}

/// The step [`DisplacementField`]'s own [`TerrainHeight::gradient`] differences over, metres.
const FIELD_GRADIENT_STEP: f32 = 1.0;

/// The field on its own is the displacement over flat ground at height 0.
impl TerrainHeight for DisplacementField {
    fn height(&self, x: f32, z: f32) -> Option<f32> {
        Some(self.displacement(x, z))
    }

    fn base_height(&self, _x: f32, _z: f32) -> Option<f32> {
        Some(0.0)
    }

    /// Central differences 1 m apart.
    fn gradient(&self, x: f32, z: f32) -> Option<[f32; 2]> {
        Some(DisplacementField::gradient(self, x, z, FIELD_GRADIENT_STEP))
    }

    fn displaced(&self) -> bool {
        !self.waves.is_empty()
    }
}

impl StateHash for WaveProfile {
    fn hash_into(&self, mix: &mut Mix) {
        let tag = match self {
            WaveProfile::Bell => 0u64,
            WaveProfile::RaisedCosine => 1u64,
            WaveProfile::CosineSquared => 2u64,
            WaveProfile::Custom(_) => 3u64,
        };
        mix.u64(tag);
    }
}

impl StateHash for FrontCut {
    fn hash_into(&self, mix: &mut Mix) {
        let tag = match self {
            FrontCut::ByProfile => 0u64,
            FrontCut::Cut => 1u64,
            FrontCut::Round => 2u64,
        };
        mix.u64(tag);
    }
}

impl StateHash for DisplacementWave {
    fn hash_into(&self, mix: &mut Mix) {
        self.centre.hash_into(mix);
        mix.u64(self.start_tick);
        self.dir.hash_into(mix);
        mix.f32(self.speed);
        mix.f32(self.radius);
        mix.f32(self.max_height);
        mix.f32(self.ramp_up);
        mix.f32(self.ramp_down);
        mix.f32(self.start_offset);
        mix.f32(self.life);
        mix.f32(self.half_width);
        mix.f32(self.start_fade);
        self.profile.hash_into(mix);
        self.front_cut.hash_into(mix);
    }
}

impl DetState for DisplacementWave {
    const STATE_TAG: [u8; 8] = *b"dispwave";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.f32(self.centre[0]);
        w.f32(self.centre[1]);
        w.u64(self.start_tick);
        match self.dir {
            Some([dx, dz]) => {
                w.bool(true);
                w.f32(dx);
                w.f32(dz);
            }
            None => w.bool(false),
        }
        w.f32(self.speed);
        w.f32(self.radius);
        w.f32(self.max_height);
        w.f32(self.ramp_up);
        w.f32(self.ramp_down);
        w.f32(self.start_offset);
        w.f32(self.life);
        w.f32(self.half_width);
        w.f32(self.start_fade);
        w.u8(match self.profile {
            WaveProfile::Bell => 0,
            WaveProfile::RaisedCosine => 1,
            WaveProfile::CosineSquared => 2,
            WaveProfile::Custom(_) => 3,
        });
        w.u8(match self.front_cut {
            FrontCut::ByProfile => 0,
            FrontCut::Cut => 1,
            FrontCut::Round => 2,
        });
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let centre = [r.f32()?, r.f32()?];
        let start_tick = r.u64()?;
        let dir = if r.bool()? {
            Some([r.f32()?, r.f32()?])
        } else {
            None
        };
        let speed = r.f32()?;
        let radius = r.f32()?;
        let max_height = r.f32()?;
        let ramp_up = r.f32()?;
        let ramp_down = r.f32()?;
        let start_offset = r.f32()?;
        let life = r.f32()?;
        let half_width = r.f32()?;
        let start_fade = r.f32()?;
        let profile = match r.u8()? {
            0 => WaveProfile::Bell,
            1 => WaveProfile::RaisedCosine,
            2 => WaveProfile::CosineSquared,
            3 => {
                return Err(DetStateError::bad_value(
                    "custom wave profile cannot be restored from snapshot",
                ));
            }
            v => return Err(DetStateError::bad_value(format_args!("wave profile {v}"))),
        };
        let front_cut = match r.u8()? {
            0 => FrontCut::ByProfile,
            1 => FrontCut::Cut,
            2 => FrontCut::Round,
            v => return Err(DetStateError::bad_value(format_args!("front cut {v}"))),
        };
        Ok(Self {
            centre,
            start_tick,
            dir,
            speed,
            radius,
            max_height,
            ramp_up,
            ramp_down,
            start_offset,
            life,
            half_width,
            start_fade,
            profile,
            front_cut,
        })
    }
}

/// Persistent field hash: folds tick, clock rate and waves in summing order; the derived
/// [`WaveIndex`] is never hashed.
impl StateHash for DisplacementField {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(self.tick);
        mix.u64(u64::from(self.tick_hz));
        mix.u64(self.waves.len() as u64);
        for w in self.waves.iter() {
            w.hash_into(mix);
        }
    }
}

impl DetState for DisplacementField {
    const STATE_TAG: [u8; 8] = *b"dispfl01";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.u64(self.tick);
        w.u32(self.tick_hz);
        w.length(self.waves.len());
        for wave in self.waves.iter() {
            wave.save(w);
        }
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let tick = r.u64()?;
        let tick_hz = r.u32()?;
        let count = r.length()?;
        let mut waves = Vec::with_capacity(count.min(256));
        for _ in 0..count {
            waves.push(DisplacementWave::load(r)?);
        }
        Ok(Self::new(tick, tick_hz, waves))
    }
}

/// One-dimensional noise: a value for every `x`, the same bits on every target.
pub trait Noise1d {
    /// The noise at `x`.
    fn sample(&self, x: f64) -> f32;
}

/// How [`GradientNoise1d`] turns a permutation entry `p` into a lattice gradient (in `f64`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LatticeGradients<'a> {
    /// `p * scale + offset`: one multiply, then one add.
    Linear {
        /// The multiplier.
        scale: f64,
        /// The offset added after it.
        offset: f64,
    },
    /// `table[p]`, 0 past the table's end.
    Table(&'a [f64]),
}

/// The fade curve [`GradientNoise1d`] blends its two lattice lines with, of the fraction `t` in `[0, 1)`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum NoiseFade {
    /// `t`.
    Linear,
    /// `t * t * (3 - 2 * t)`.
    Cubic,
    /// `t * t * t * (t * (t * 6 - 15) + 10)`.
    #[default]
    Quintic,
}

impl NoiseFade {
    fn at(self, t: f64) -> f64 {
        match self {
            NoiseFade::Linear => t,
            NoiseFade::Cubic => t * t * (3.0 - 2.0 * t),
            NoiseFade::Quintic => t * t * t * (t * (t * 6.0 - 15.0) + 10.0),
        }
    }
}

/// One-dimensional gradient noise (Perlin's construction) with every constant a parameter.
///
/// For a finite `x` and a non-empty `perm` of length `n`, in `f64` with rounding at each step:
///
/// ```text
/// cell = floor(x)
/// t    = x - cell
/// i    = cell rem_euclid n             (exact), j = (i + 1) mod n
/// gi   = gradient(perm[i]), gj = gradient(perm[j])   (LatticeGradients)
/// near = gi * t
/// far  = gj * (t - 1)
/// f    = fade(t)                       (NoiseFade)
/// out  = amplitude * (near + f * (far - near))
/// ```
///
/// and the result is `out` rounded to `f32`. 0 for a non-finite `x` or an empty table. With `n` entries
/// the noise repeats every `n` units and is 0 at every whole number.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GradientNoise1d<'a> {
    /// The permutation table: lattice point `i` reads entry `i mod n`.
    pub perm: &'a [u8],
    /// How an entry becomes a gradient.
    pub gradients: LatticeGradients<'a>,
    /// The blend curve.
    pub fade: NoiseFade,
    /// The factor on the blend.
    pub amplitude: f64,
}

impl<'a> GradientNoise1d<'a> {
    /// Regia's noise over `perm`: entries spread evenly over `[-1, 1]` (`p * (2 / 255) - 1`), the quintic
    /// fade, and an amplitude of 2, so the noise spans `[-1, 1]`.
    #[must_use]
    pub const fn regia(perm: &'a [u8]) -> Self {
        GradientNoise1d {
            perm,
            gradients: LatticeGradients::Linear {
                scale: 2.0 / 255.0,
                offset: -1.0,
            },
            fade: NoiseFade::Quintic,
            amplitude: 2.0,
        }
    }

    fn gradient(&self, k: usize) -> f64 {
        let p = self.perm[k];
        match self.gradients {
            LatticeGradients::Linear { scale, offset } => f64::from(p) * scale + offset,
            LatticeGradients::Table(table) => table.get(usize::from(p)).copied().unwrap_or(0.0),
        }
    }
}

impl Noise1d for GradientNoise1d<'_> {
    fn sample(&self, x: f64) -> f32 {
        let n = self.perm.len();
        if !x.is_finite() || n == 0 {
            return 0.0;
        }
        let cell = x.floor();
        let t = x - cell;
        // `cell mod n`, exact for every finite `f64` (the remainder is representable).
        let i = cell.rem_euclid(n as f64) as usize;
        let j = if i + 1 >= n { 0 } else { i + 1 };
        let near = self.gradient(i) * t;
        let far = self.gradient(j) * (t - 1.0);
        let f = self.fade.at(t);
        (self.amplitude * (near + f * (far - near))) as f32
    }
}

/// Regia's one-dimensional gradient noise at `x` over a 256-entry permutation ([`GradientNoise1d::regia`]):
/// in `[-1, 1]`, 0 at every whole number, repeating every 256 units; 0 for a non-finite `x`.
#[must_use]
pub fn gradient_noise_1d(x: f64, perm: &[u8; 256]) -> f32 {
    GradientNoise1d::regia(perm).sample(x)
}

// ---- Integer-millimetre height-delta hook and deterministic dirty-cell list ----

/// One height-grid cell (`col`, `row` in world-ordered cell coordinates `0..cols - 1`,
/// `0..rows - 1`) whose corner heights changed during a displacement edit or wave advance.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct DirtyCell {
    /// World-ordered cell column.
    pub col: u32,
    /// World-ordered cell row.
    pub row: u32,
}

impl Ord for DirtyCell {
    #[inline]
    fn cmp(&self, other: &Self) -> core::cmp::Ordering {
        self.row.cmp(&other.row).then_with(|| self.col.cmp(&other.col))
    }
}

impl PartialOrd for DirtyCell {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Parameterized unit scale and safety clamps for [`HeightDeltaField`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HeightDeltaLimits {
    /// Meters per integer unit for all edit positions, radii and magnitudes, including fields
    /// named `_mm`. Default: `0.001` (1 mm). Must be finite and positive.
    /// Parabolic edits round world lattice coordinates to these units (ties away from zero),
    /// saturate conversion to i64, reject coordinates outside the radius before squaring,
    /// then evaluate in i128 and clamp the accumulated delta to `min_mm..=max_mm`.
    pub unit_m: f32,
    /// Minimum accumulated vertex delta in integer units. Default: `-1_000_000` (-1000 m).
    pub min_mm: i32,
    /// Maximum accumulated vertex delta in integer units. Default: `1_000_000` (+1000 m).
    pub max_mm: i32,
}

impl HeightDeltaLimits {
    /// Neutral engine defaults: 1 mm integer units clamped to `[-1_000_000, 1_000_000]` mm.
    pub const REGIA: Self = Self {
        unit_m: 0.001,
        min_mm: -1_000_000,
        max_mm: 1_000_000,
    };
}

impl Default for HeightDeltaLimits {
    fn default() -> Self {
        Self::REGIA
    }
}

/// A deterministic displacement edit applied to a height-field body at Stage 0 of a world step.
/// All `_mm` values use [`HeightDeltaLimits::unit_m`] meters per unit (millimeters by default).
/// For parabolic edits, each lattice coordinate is computed as `origin + index * spacing` in
/// `f32`, converted to `f64`, multiplied by `1 / f64::from(unit_m)`, rounded with ties away from
/// zero, then saturated to `i64`. Coordinate differences, squares and the profile numerator use
/// `i128`; integer division precedes the crater's sign change and accumulated-delta saturation.
#[derive(Clone, Debug, PartialEq)]
pub enum HeightDeltaEdit {
    /// Explicit per-vertex integer-unit delta additions `(world_col, world_row, delta_mm)`,
    /// applied in ascending `(row, col)` order.
    VertexDeltas(Vec<(u32, u32, i32)>),
    /// Explicit per-vertex integer-unit absolute delta overrides
    /// `(world_col, world_row, value_mm)`, applied in ascending `(row, col)` order.
    VertexSet(Vec<(u32, u32, i32)>),
    /// Parabolic integer-unit crater: lowers vertices strictly inside `radius_mm` of
    /// `center_mm` by `depth_mm * (r² - d²) div_euclid r²` in `i128`.
    Crater {
        /// World `(x, z)` center in configured integer units.
        center_mm: [i32; 2],
        /// Radius in configured integer units (`> 0`, through `i32::MAX`).
        radius_mm: i32,
        /// Center depth in configured integer units (`>= 0`, through `i32::MAX`).
        depth_mm: i32,
    },
    /// Parabolic integer-unit raise/berm: raises vertices strictly inside `radius_mm` of
    /// `center_mm` by `height_mm * (r² - d²) div_euclid r²` in `i128`.
    Raise {
        /// World `(x, z)` center in configured integer units.
        center_mm: [i32; 2],
        /// Radius in configured integer units (`> 0`, through `i32::MAX`).
        radius_mm: i32,
        /// Center raise in configured integer units (`>= 0`, through `i32::MAX`).
        height_mm: i32,
    },
    /// Attach an analytic [`DisplacementWave`] (quake front or ring) to the height field.
    Quake(DisplacementWave),
}

impl StateHash for HeightDeltaEdit {
    fn hash_into(&self, mix: &mut Mix) {
        match self {
            HeightDeltaEdit::VertexDeltas(entries) => {
                mix.u64(0);
                mix.u64(entries.len() as u64);
                for &(c, r, d) in entries {
                    mix.u64(u64::from(c));
                    mix.u64(u64::from(r));
                    mix.u64(i64::from(d) as u64);
                }
            }
            HeightDeltaEdit::VertexSet(entries) => {
                mix.u64(1);
                mix.u64(entries.len() as u64);
                for &(c, r, v) in entries {
                    mix.u64(u64::from(c));
                    mix.u64(u64::from(r));
                    mix.u64(i64::from(v) as u64);
                }
            }
            HeightDeltaEdit::Crater {
                center_mm,
                radius_mm,
                depth_mm,
            } => {
                mix.u64(2);
                mix.u64(i64::from(center_mm[0]) as u64);
                mix.u64(i64::from(center_mm[1]) as u64);
                mix.u64(i64::from(*radius_mm) as u64);
                mix.u64(i64::from(*depth_mm) as u64);
            }
            HeightDeltaEdit::Raise {
                center_mm,
                radius_mm,
                height_mm,
            } => {
                mix.u64(3);
                mix.u64(i64::from(center_mm[0]) as u64);
                mix.u64(i64::from(center_mm[1]) as u64);
                mix.u64(i64::from(*radius_mm) as u64);
                mix.u64(i64::from(*height_mm) as u64);
            }
            HeightDeltaEdit::Quake(wave) => {
                mix.u64(4);
                wave.hash_into(mix);
            }
        }
    }
}

impl DetState for HeightDeltaEdit {
    const STATE_TAG: [u8; 8] = *b"hdeltedt";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        match self {
            HeightDeltaEdit::VertexDeltas(entries) => {
                w.u8(0);
                w.length(entries.len());
                for &(c, r, d) in entries {
                    w.u32(c);
                    w.u32(r);
                    w.i32(d);
                }
            }
            HeightDeltaEdit::VertexSet(entries) => {
                w.u8(1);
                w.length(entries.len());
                for &(c, r, v) in entries {
                    w.u32(c);
                    w.u32(r);
                    w.i32(v);
                }
            }
            HeightDeltaEdit::Crater {
                center_mm,
                radius_mm,
                depth_mm,
            } => {
                w.u8(2);
                w.i32(center_mm[0]);
                w.i32(center_mm[1]);
                w.i32(*radius_mm);
                w.i32(*depth_mm);
            }
            HeightDeltaEdit::Raise {
                center_mm,
                radius_mm,
                height_mm,
            } => {
                w.u8(3);
                w.i32(center_mm[0]);
                w.i32(center_mm[1]);
                w.i32(*radius_mm);
                w.i32(*height_mm);
            }
            HeightDeltaEdit::Quake(wave) => {
                w.u8(4);
                wave.save(w);
            }
        }
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        match r.u8()? {
            0 => {
                let len = r.length()?;
                let mut entries = Vec::with_capacity(len.min(256));
                for _ in 0..len {
                    entries.push((r.u32()?, r.u32()?, r.i32()?));
                }
                Ok(HeightDeltaEdit::VertexDeltas(entries))
            }
            1 => {
                let len = r.length()?;
                let mut entries = Vec::with_capacity(len.min(256));
                for _ in 0..len {
                    entries.push((r.u32()?, r.u32()?, r.i32()?));
                }
                Ok(HeightDeltaEdit::VertexSet(entries))
            }
            2 => Ok(HeightDeltaEdit::Crater {
                center_mm: [r.i32()?, r.i32()?],
                radius_mm: r.i32()?,
                depth_mm: r.i32()?,
            }),
            3 => Ok(HeightDeltaEdit::Raise {
                center_mm: [r.i32()?, r.i32()?],
                radius_mm: r.i32()?,
                height_mm: r.i32()?,
            }),
            4 => Ok(HeightDeltaEdit::Quake(DisplacementWave::load(r)?)),
            v => Err(DetStateError::bad_value(format_args!("height delta edit {v}"))),
        }
    }
}

/// Mutable handle passed to a [`HeightDeltaHook`] for writing integer-millimetre vertex deltas
/// while tracking every touched cell deterministically.
pub struct HeightDeltaWriter<'a> {
    field: &'a mut HeightDeltaField,
    touched_vertices: Vec<(u32, u32)>,
    min_prev_shift_mm: i32,
    max_prev_shift_mm: i32,
}

impl HeightDeltaWriter<'_> {
    /// Grid vertex column count.
    #[inline]
    #[must_use]
    pub fn cols(&self) -> u32 {
        self.field.cols
    }

    /// Grid vertex row count.
    #[inline]
    #[must_use]
    pub fn rows(&self) -> u32 {
        self.field.rows
    }

    /// Active integer-mm limits and unit scale.
    #[inline]
    #[must_use]
    pub fn limits(&self) -> HeightDeltaLimits {
        self.field.limits
    }

    /// Current accumulated delta at world-ordered vertex `(col, row)`, in integer units (`0` if
    /// out of bounds or untouched).
    #[inline]
    #[must_use]
    pub fn current_delta_mm(&self, col: u32, row: u32) -> i32 {
        self.field.delta_mm(col as usize, row as usize)
    }

    /// Add `delta_mm` to world-ordered vertex `(col, row)`, saturating and clamping to
    /// [`HeightDeltaLimits`]. Records the vertex as touched if its value changed.
    pub fn add_delta_mm(&mut self, col: u32, row: u32, delta_mm: i32) {
        if col >= self.field.cols || row >= self.field.rows || delta_mm == 0 {
            return;
        }
        let prev = self.current_delta_mm(col, row);
        let next = prev
            .saturating_add(delta_mm)
            .clamp(self.field.limits.min_mm, self.field.limits.max_mm);
        if next != prev {
            self.field.ensure_storage();
            self.field.deltas_mm[(row as usize) * (self.field.cols as usize) + (col as usize)] = next;
            self.touched_vertices.push((col, row));
            let shift = prev.saturating_sub(next);
            if shift < self.min_prev_shift_mm {
                self.min_prev_shift_mm = shift;
            }
            if shift > self.max_prev_shift_mm {
                self.max_prev_shift_mm = shift;
            }
        }
    }

    /// Set the accumulated delta at world-ordered vertex `(col, row)` to `value_mm`, clamped to
    /// [`HeightDeltaLimits`]. Records the vertex as touched if its value changed.
    pub fn set_delta_mm(&mut self, col: u32, row: u32, value_mm: i32) {
        if col >= self.field.cols || row >= self.field.rows {
            return;
        }
        let prev = self.current_delta_mm(col, row);
        let next = value_mm.clamp(self.field.limits.min_mm, self.field.limits.max_mm);
        if next != prev {
            self.field.ensure_storage();
            self.field.deltas_mm[(row as usize) * (self.field.cols as usize) + (col as usize)] = next;
            self.touched_vertices.push((col, row));
            let shift = prev.saturating_sub(next);
            if shift < self.min_prev_shift_mm {
                self.min_prev_shift_mm = shift;
            }
            if shift > self.max_prev_shift_mm {
                self.max_prev_shift_mm = shift;
            }
        }
    }

    /// Convert all touched vertices into a strictly ascending, deduplicated list of incident
    /// [`DirtyCell`]s and the `(min_shift_m, max_shift_m)` height shift range (`prev - next`).
    fn into_dirty_cells_and_shift(self) -> (Vec<DirtyCell>, (f32, f32)) {
        let shift = (
            self.min_prev_shift_mm as f32 * self.field.limits.unit_m,
            self.max_prev_shift_mm as f32 * self.field.limits.unit_m,
        );
        let cell_cols = self.field.cols.saturating_sub(1);
        let cell_rows = self.field.rows.saturating_sub(1);
        if cell_cols == 0 || cell_rows == 0 || self.touched_vertices.is_empty() {
            return (Vec::new(), shift);
        }
        let mut cells = Vec::with_capacity(self.touched_vertices.len() * 4);
        for (vx, vz) in self.touched_vertices {
            let c0 = vx.saturating_sub(1).min(cell_cols - 1);
            let c1 = vx.min(cell_cols - 1);
            let r0 = vz.saturating_sub(1).min(cell_rows - 1);
            let r1 = vz.min(cell_rows - 1);
            for r in r0..=r1 {
                for c in c0..=c1 {
                    cells.push(DirtyCell { col: c, row: r });
                }
            }
        }
        cells.sort_unstable();
        cells.dedup();
        (cells, shift)
    }
}

/// Escape-hatch hook letting external callers (such as cone-dig or ring-raise tools) write
/// integer-millimetre height deltas into a [`HeightDeltaField`] and obtain the deterministic
/// dirty-cell list.
pub trait HeightDeltaHook {
    /// Apply integer-millimetre edits through `writer` against `grid`.
    fn apply(&self, grid: &crate::geom::height::HeightGrid, writer: &mut HeightDeltaWriter<'_>);
}

/// Persistent integer-millimetre vertex height deltas and analytic [`DisplacementWave`]s attached
/// to a [`crate::geom::tri_source::HeightField`].
///
/// Deltas are stored lazily (empty until the first non-zero edit), so an unedited height field
/// carries zero memory overhead. Every edit and wave advance returns a strictly ascending,
/// deduplicated [`DirtyCell`] list used to wake overlapping bodies and re-settle debris.
#[derive(Clone, Debug, PartialEq)]
pub struct HeightDeltaField {
    cols: u32,
    rows: u32,
    limits: HeightDeltaLimits,
    deltas_mm: Vec<i32>,
    waves: Vec<DisplacementWave>,
    tick: u64,
    tick_hz: u32,
}

impl HeightDeltaField {
    /// Create an empty displacement field sized for a `cols x rows` height grid at 60 Hz.
    #[must_use]
    pub fn new(cols: usize, rows: usize) -> Self {
        Self {
            cols: cols as u32,
            rows: rows as u32,
            limits: HeightDeltaLimits::REGIA,
            deltas_mm: Vec::new(),
            waves: Vec::new(),
            tick: 0,
            tick_hz: 60,
        }
    }

    /// Override the integer unit scale and safety clamps.
    #[must_use]
    pub fn with_limits(mut self, limits: HeightDeltaLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Override the wave clock rate (`tick_hz`, clamped to `>= 1`).
    #[must_use]
    pub fn with_tick_hz(mut self, tick_hz: u32) -> Self {
        self.tick_hz = tick_hz.max(1);
        self
    }

    /// Whether neither vertex deltas nor analytic waves are active.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.deltas_mm.is_empty() && self.waves.is_empty()
    }

    /// Whether any analytic waves are attached.
    #[inline]
    #[must_use]
    pub fn has_waves(&self) -> bool {
        !self.waves.is_empty()
    }

    /// Current wave tick.
    #[inline]
    #[must_use]
    pub fn tick(&self) -> u64 {
        self.tick
    }

    /// Wave clock rate, ticks per second.
    #[inline]
    #[must_use]
    pub fn tick_hz(&self) -> u32 {
        self.tick_hz
    }

    /// Active integer-mm limits and unit scale.
    #[inline]
    #[must_use]
    pub fn limits(&self) -> HeightDeltaLimits {
        self.limits
    }

    /// Attached analytic waves, in summing order.
    #[inline]
    #[must_use]
    pub fn waves(&self) -> &[DisplacementWave] {
        &self.waves
    }

    fn ensure_storage(&mut self) {
        if self.deltas_mm.is_empty() {
            self.deltas_mm = vec![0; (self.cols as usize).saturating_mul(self.rows as usize)];
        }
    }

    /// Accumulated integer delta at world-ordered vertex `(world_col, world_row)`.
    #[inline]
    #[must_use]
    pub fn delta_mm(&self, world_col: usize, world_row: usize) -> i32 {
        if self.deltas_mm.is_empty() || world_col >= self.cols as usize || world_row >= self.rows as usize {
            return 0;
        }
        self.deltas_mm[world_row * (self.cols as usize) + world_col]
    }

    /// Accumulated height delta at world-ordered vertex `(world_col, world_row)` in metres.
    #[inline]
    #[must_use]
    pub fn delta_m(&self, world_col: usize, world_row: usize) -> f32 {
        let mm = self.delta_mm(world_col, world_row);
        if mm == 0 {
            0.0
        } else {
            mm as f32 * self.limits.unit_m
        }
    }

    #[inline]
    fn tick_dt(&self) -> f32 {
        let hz = if self.tick_hz == 0 { 1 } else { self.tick_hz };
        1.0 / hz as f32
    }

    /// Summed analytic wave height at world `(x, z)` on [`Self::tick`], metres.
    #[inline]
    #[must_use]
    pub fn wave_displacement(&self, x: f32, z: f32) -> f32 {
        self.wave_displacement_at_tick(x, z, self.tick)
    }

    /// Summed analytic wave height at world `(x, z)` on `tick`, metres.
    #[inline]
    #[must_use]
    pub fn wave_displacement_at_tick(&self, x: f32, z: f32, tick: u64) -> f32 {
        if self.waves.is_empty() {
            return 0.0;
        }
        let dt = self.tick_dt();
        let mut h = 0.0f32;
        for w in &self.waves {
            h += w.displacement(x, z, tick, dt);
        }
        h
    }

    /// Total height delta (integer-mm delta plus analytic waves) at world-ordered vertex
    /// `(world_col, world_row)` of `grid`, in metres.
    #[inline]
    #[must_use]
    pub fn total_vertex_delta_m(
        &self,
        grid: &crate::geom::height::HeightGrid,
        world_col: usize,
        world_row: usize,
    ) -> f32 {
        let mut d = self.delta_m(world_col, world_row);
        if !self.waves.is_empty() {
            let f = grid.frame();
            let x = f.origin[0] + world_col as f32 * f.spacing;
            let z = f.origin[1] + world_row as f32 * f.spacing;
            d += self.wave_displacement(x, z);
        }
        d
    }

    /// Collect all grid cells touched by a single wave at `tick`.
    fn wave_dirty_cells(
        grid: &crate::geom::height::HeightGrid,
        wave: &DisplacementWave,
        tick: u64,
        dt: f32,
        out: &mut Vec<DirtyCell>,
    ) {
        let cell_cols = grid.cols().saturating_sub(1);
        let cell_rows = grid.rows().saturating_sub(1);
        if cell_cols == 0 || cell_rows == 0 {
            return;
        }
        let f = grid.frame();
        match wave.reach_box(tick, dt) {
            Reach::Nowhere => {}
            Reach::Unknown => {
                for r in 0..cell_rows {
                    for c in 0..cell_cols {
                        out.push(DirtyCell {
                            col: c as u32,
                            row: r as u32,
                        });
                    }
                }
            }
            Reach::Within([x0, z0, x1, z1]) => {
                let grid_x0 = f.origin[0];
                let grid_z0 = f.origin[1];
                let grid_x1 = grid_x0 + cell_cols as f32 * f.spacing;
                let grid_z1 = grid_z0 + cell_rows as f32 * f.spacing;
                if x1 < grid_x0 || x0 > grid_x1 || z1 < grid_z0 || z0 > grid_z1 {
                    return;
                }
                let inv_s = 1.0 / f.spacing;
                let c0 = (((x0 - grid_x0) * inv_s).floor() as isize - 1).max(0) as usize;
                let c1 = (((x1 - grid_x0) * inv_s).floor() as isize + 1).clamp(0, (cell_cols - 1) as isize)
                    as usize;
                let r0 = (((z0 - grid_z0) * inv_s).floor() as isize - 1).max(0) as usize;
                let r1 = (((z1 - grid_z0) * inv_s).floor() as isize + 1).clamp(0, (cell_rows - 1) as isize)
                    as usize;
                for r in r0..=r1 {
                    for c in c0..=c1 {
                        out.push(DirtyCell {
                            col: c as u32,
                            row: r as u32,
                        });
                    }
                }
            }
        }
    }

    /// Apply a custom [`HeightDeltaHook`] and return the strictly ascending, deduplicated
    /// [`DirtyCell`] list.
    pub fn apply_hook(
        &mut self,
        grid: &crate::geom::height::HeightGrid,
        hook: &dyn HeightDeltaHook,
    ) -> Vec<DirtyCell> {
        self.apply_hook_with_shift(grid, hook).0
    }

    pub(crate) fn apply_hook_with_shift(
        &mut self,
        grid: &crate::geom::height::HeightGrid,
        hook: &dyn HeightDeltaHook,
    ) -> (Vec<DirtyCell>, (f32, f32)) {
        let mut writer = HeightDeltaWriter {
            field: self,
            touched_vertices: Vec::new(),
            min_prev_shift_mm: 0,
            max_prev_shift_mm: 0,
        };
        hook.apply(grid, &mut writer);
        writer.into_dirty_cells_and_shift()
    }

    /// Apply a [`HeightDeltaEdit`] deterministically and return the strictly ascending,
    /// deduplicated [`DirtyCell`] list.
    pub fn apply_edit(
        &mut self,
        grid: &crate::geom::height::HeightGrid,
        edit: &HeightDeltaEdit,
    ) -> Vec<DirtyCell> {
        self.apply_edit_with_shift(grid, edit).0
    }

    pub(crate) fn apply_edit_with_shift(
        &mut self,
        grid: &crate::geom::height::HeightGrid,
        edit: &HeightDeltaEdit,
    ) -> (Vec<DirtyCell>, (f32, f32)) {
        match edit {
            HeightDeltaEdit::VertexDeltas(entries) => {
                let mut sorted = entries.clone();
                sorted.sort_unstable_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
                let mut writer = HeightDeltaWriter {
                    field: self,
                    touched_vertices: Vec::new(),
                    min_prev_shift_mm: 0,
                    max_prev_shift_mm: 0,
                };
                for (c, r, d) in sorted {
                    writer.add_delta_mm(c, r, d);
                }
                writer.into_dirty_cells_and_shift()
            }
            HeightDeltaEdit::VertexSet(entries) => {
                let mut sorted = entries.clone();
                sorted.sort_unstable_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
                let mut writer = HeightDeltaWriter {
                    field: self,
                    touched_vertices: Vec::new(),
                    min_prev_shift_mm: 0,
                    max_prev_shift_mm: 0,
                };
                for (c, r, v) in sorted {
                    writer.set_delta_mm(c, r, v);
                }
                writer.into_dirty_cells_and_shift()
            }
            HeightDeltaEdit::Crater {
                center_mm,
                radius_mm,
                depth_mm,
            } => self.apply_parabolic(grid, *center_mm, *radius_mm, *depth_mm, -1),
            HeightDeltaEdit::Raise {
                center_mm,
                radius_mm,
                height_mm,
            } => self.apply_parabolic(grid, *center_mm, *radius_mm, *height_mm, 1),
            HeightDeltaEdit::Quake(wave) => {
                self.waves.push(*wave);
                let dt = self.tick_dt();
                let mut dirty = Vec::new();
                Self::wave_dirty_cells(grid, wave, self.tick, dt, &mut dirty);
                dirty.sort_unstable();
                dirty.dedup();
                let amp = if wave.max_height.is_finite() && wave.max_height > 0.0 {
                    wave.max_height
                } else {
                    0.0
                };
                (dirty, (-amp, 0.0))
            }
        }
    }

    fn apply_parabolic(
        &mut self,
        grid: &crate::geom::height::HeightGrid,
        center_mm: [i32; 2],
        radius_mm: i32,
        magnitude_mm: i32,
        sign: i128,
    ) -> (Vec<DirtyCell>, (f32, f32)) {
        if radius_mm <= 0
            || magnitude_mm <= 0
            || !(self.limits.unit_m.is_finite() && self.limits.unit_m > 0.0)
        {
            return (Vec::new(), (0.0, 0.0));
        }
        let inv_unit = 1.0 / f64::from(self.limits.unit_m);
        let r = i128::from(radius_mm);
        let r2 = r * r;
        let mag = i128::from(magnitude_mm);
        let f = grid.frame();
        let cols = self.cols as usize;
        let rows = self.rows as usize;

        let mut writer = HeightDeltaWriter {
            field: self,
            touched_vertices: Vec::new(),
            min_prev_shift_mm: 0,
            max_prev_shift_mm: 0,
        };
        for vz in 0..rows {
            let wz_mm = (f64::from(f.origin[1] + vz as f32 * f.spacing) * inv_unit).round() as i64;
            let dz = i128::from(wz_mm) - i128::from(center_mm[1]);
            if dz.abs() >= r {
                continue;
            }
            let dz2 = dz * dz;
            if dz2 >= r2 {
                continue;
            }
            for vx in 0..cols {
                let wx_mm = (f64::from(f.origin[0] + vx as f32 * f.spacing) * inv_unit).round() as i64;
                let dx = i128::from(wx_mm) - i128::from(center_mm[0]);
                if dx.abs() >= r {
                    continue;
                }
                let d2 = dx * dx + dz2;
                if d2 < r2 {
                    let delta = ((mag * (r2 - d2)).div_euclid(r2) * sign)
                        .clamp(i128::from(i32::MIN), i128::from(i32::MAX))
                        as i32;
                    writer.add_delta_mm(vx as u32, vz as u32, delta);
                }
            }
        }
        writer.into_dirty_cells_and_shift()
    }

    /// Advance the analytic wave tick to `new_tick`, returning the strictly ascending, deduplicated
    /// [`DirtyCell`] list of every cell touched by any wave on the previous or new tick.
    pub fn advance_tick(&mut self, grid: &crate::geom::height::HeightGrid, new_tick: u64) -> Vec<DirtyCell> {
        let prev_tick = self.tick;
        self.tick = new_tick;
        if self.waves.is_empty() || new_tick == prev_tick {
            return Vec::new();
        }
        let dt = self.tick_dt();
        let mut dirty = Vec::new();
        for w in &self.waves {
            Self::wave_dirty_cells(grid, w, prev_tick, dt, &mut dirty);
            Self::wave_dirty_cells(grid, w, new_tick, dt, &mut dirty);
        }
        dirty.sort_unstable();
        dirty.dedup();
        dirty
    }
}

impl StateHash for HeightDeltaField {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(u64::from(self.cols));
        mix.u64(u64::from(self.rows));
        mix.f32(self.limits.unit_m);
        mix.u64(i64::from(self.limits.min_mm) as u64);
        mix.u64(i64::from(self.limits.max_mm) as u64);
        mix.u64(self.deltas_mm.len() as u64);
        for &d in &self.deltas_mm {
            mix.u64(i64::from(d) as u64);
        }
        mix.u64(self.waves.len() as u64);
        for w in &self.waves {
            w.hash_into(mix);
        }
        mix.u64(self.tick);
        mix.u64(u64::from(self.tick_hz));
    }
}

impl DetState for HeightDeltaField {
    const STATE_TAG: [u8; 8] = *b"hdelta01";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.u32(self.cols);
        w.u32(self.rows);
        w.f32(self.limits.unit_m);
        w.i32(self.limits.min_mm);
        w.i32(self.limits.max_mm);
        w.length(self.deltas_mm.len());
        for &d in &self.deltas_mm {
            w.i32(d);
        }
        w.length(self.waves.len());
        for wave in &self.waves {
            wave.save(w);
        }
        w.u64(self.tick);
        w.u32(self.tick_hz);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let cols = r.u32()?;
        let rows = r.u32()?;
        let limits = HeightDeltaLimits {
            unit_m: r.f32()?,
            min_mm: r.i32()?,
            max_mm: r.i32()?,
        };
        if !(limits.unit_m.is_finite() && limits.unit_m > 0.0) || limits.min_mm > limits.max_mm {
            return Err(DetStateError::bad_value("height delta limits"));
        }
        let d_len = r.length()?;
        let expected = (cols as usize)
            .checked_mul(rows as usize)
            .ok_or_else(|| DetStateError::bad_value("height delta grid overflow"))?;
        if d_len != 0 && d_len != expected {
            return Err(DetStateError::bad_value(format_args!(
                "height delta count {d_len} != {expected}"
            )));
        }
        let mut deltas_mm = Vec::with_capacity(d_len.min(4096));
        for _ in 0..d_len {
            deltas_mm.push(r.i32()?);
        }
        let w_len = r.length()?;
        let mut waves = Vec::with_capacity(w_len.min(64));
        for _ in 0..w_len {
            waves.push(DisplacementWave::load(r)?);
        }
        let tick = r.u64()?;
        let tick_hz = r.u32()?.max(1);
        Ok(Self {
            cols,
            rows,
            limits,
            deltas_mm,
            waves,
            tick,
            tick_hz,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The Hann window `0.5 + 0.5 * cos(π |u|)` for `|u| < 1`, 0 from 1 on and for NaN. The cosine's
    /// rounding near `u = ±1` can leave the sum a hair under 0; that reads `+0.0`.
    fn raised_cosine(u: f32) -> f32 {
        WaveProfile::RaisedCosine.shape(u)
    }

    const TICK_HZ: u32 = 60;
    const DT: f32 = 1.0 / TICK_HZ as f32;

    /// A wave shaped by the ring keys `radius`, `max_height`, ramps 2.5 s and 1.5 s, half width 7 m and a
    /// 6 m start fade.
    fn keys(radius: f32, max_height: f32) -> DisplacementWave {
        DisplacementWave {
            radius,
            max_height,
            ramp_up: 2.5,
            ramp_down: 1.5,
            half_width: 7.0,
            start_fade: 6.0,
            ..DisplacementWave::default()
        }
    }

    /// The wave index sums only the waves that reach a point, and that sum is the sum of every wave to
    /// the bit, on the field's tick and the one before, at random points and at points just inside and
    /// outside each wave's round edge.
    #[test]
    fn the_indexed_sum_is_the_full_sum_to_the_bit() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 40) as f32 / (1u64 << 24) as f32
        };
        let tick = 1000u64;
        let mut waves = Vec::new();
        for i in 0..60 {
            let (x, z) = (rnd() * 4000.0 - 2000.0, rnd() * 4000.0 - 2000.0);
            let (height, radius) = (4.0 + rnd() * 8.0, 10.0 + rnd() * 60.0);
            let start = tick - (rnd() * 400.0) as u64;
            let mut w = DisplacementWave {
                centre: [x, z],
                start_tick: start,
                ..keys(radius, height)
            };
            if i % 4 != 0 {
                let (vx, vz) = (rnd() - 0.5, rnd() - 0.5);
                let len = DetMath::sqrt(&PortableTrig, vx * vx + vz * vz);
                w.dir = Some([vx / len, vz / len]);
                w.speed = 20.0 + rnd() * 180.0;
                w.life = 1.0 + rnd() * 6.0;
            }
            waves.push(w);
        }
        let field = DisplacementField::new(tick, TICK_HZ, waves.clone());
        let index = field.index().expect("the waves are bounded");
        let mut points: Vec<(f32, f32)> = (0..20_000)
            .map(|_| (rnd() * 4400.0 - 2200.0, rnd() * 4400.0 - 2200.0))
            .collect();
        for w in &waves {
            for t in [tick, tick - 1] {
                let (cx, cz, r) = match w.dir {
                    None => (w.centre[0], w.centre[1], w.ring_reach()),
                    Some(d) => {
                        let run = w.speed * w.age(t, DT);
                        (w.centre[0] + d[0] * run, w.centre[1] + d[1] * run, w.radius)
                    }
                };
                for k in 0..64 {
                    let a = k as f32 * 0.0982;
                    let (sin, cos) = DetMath::sin_cos(&PortableTrig, a);
                    for d in [r - 0.01, r, r + 0.01, r * 0.5] {
                        points.push((cx + cos * d, cz + sin * d));
                    }
                }
            }
        }
        let (mut listed, mut moved) = (0usize, 0usize);
        for &(x, z) in &points {
            listed += index.at(x, z).expect("a number").len();
            for t in [tick, tick - 1] {
                let all = field.displacement_unindexed(x, z, t);
                assert_eq!(
                    field.displacement_at(x, z, t).to_bits(),
                    all.to_bits(),
                    "({x}, {z}) at {t}"
                );
                moved += usize::from(all != 0.0);
            }
        }
        assert!(
            moved > 1000,
            "the edges are tested where the ground moves ({moved})"
        );
        assert!(
            listed * 10 < points.len() * waves.len(),
            "most waves are left out ({listed})"
        );
        // The rate and the slope read the same sums.
        for &(x, z) in points.iter().step_by(7) {
            let full = (field.displacement_unindexed(x, z, tick)
                - field.displacement_unindexed(x, z, tick - 1))
                / DT;
            assert_eq!(field.rise_rate(x, z).to_bits(), full.to_bits());
        }
        // A live wave that cannot be bounded leaves the field without an index (every wave summed); a
        // dead one is 0 wherever it is.
        let live = DisplacementWave {
            start_tick: tick - 100,
            dir: None,
            ..waves[0]
        };
        let odd = DisplacementWave {
            centre: [f32::NAN, live.centre[1]],
            ..live
        };
        assert!(
            DisplacementField::new(tick, TICK_HZ, vec![live, odd])
                .index()
                .is_none()
        );
        let dead = DisplacementWave {
            start_tick: tick - 1000,
            ..odd
        };
        assert!(
            DisplacementField::new(tick, TICK_HZ, vec![live, dead])
                .index()
                .is_some()
        );
        // Points that are not numbers take every wave.
        assert!(index.at(f32::NAN, 0.0).is_none());
    }

    #[test]
    fn the_noise_is_zero_on_the_lattice_bounded_and_periodic() {
        let perm: [u8; 256] = core::array::from_fn(|i| (i * 7 % 256) as u8);
        for k in -600..600 {
            assert_eq!(gradient_noise_1d(f64::from(k), &perm), 0.0, "{k}");
        }
        let mut seen = [false, false];
        for k in 0..20_000 {
            let x = -2000.0 + f64::from(k) * 0.2003;
            let n = gradient_noise_1d(x, &perm);
            assert!((-1.0..=1.0).contains(&n), "{x}: {n}");
            assert_eq!(n.to_bits(), gradient_noise_1d(x + 256.0, &perm).to_bits(), "{x}");
            seen[usize::from(n > 0.0)] |= n != 0.0;
        }
        assert_eq!(seen, [true, true], "both signs occur");
        // Far out every `f64` is a whole number, and so a lattice point.
        for x in [1.0e19, -1.0e19, 3.0e300, -3.0e300, f64::MAX, f64::MIN] {
            assert_eq!(gradient_noise_1d(x, &perm), 0.0, "{x}");
        }
        assert_eq!(gradient_noise_1d(f64::NAN, &perm), 0.0);
        assert_eq!(gradient_noise_1d(f64::INFINITY, &perm), 0.0);
    }

    #[test]
    fn the_hann_profile_is_one_at_the_middle_half_at_a_half_and_never_negative() {
        assert_eq!(raised_cosine(0.0), 1.0);
        assert!((raised_cosine(0.5) - 0.5).abs() < 1e-6);
        assert!((raised_cosine(-0.5) - 0.5).abs() < 1e-6);
        for k in 0..=4000 {
            let u = -1.2 + k as f32 * 0.0006;
            let v = raised_cosine(u);
            assert!(v.is_sign_positive() && v <= 1.0, "{u}: {v}");
            assert_eq!(v.to_bits(), raised_cosine(-u).to_bits(), "{u}");
        }
        assert_eq!(raised_cosine(1.0).to_bits(), 0);
        assert_eq!(raised_cosine(f32::NAN).to_bits(), 0);
    }
}

#[cfg(test)]
mod limit_load_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use crate::state::{DetReader, DetWriter};

    #[test]
    fn height_delta_field_load_rejects_inverted_limits() {
        let field = HeightDeltaField::new(2, 2).with_limits(HeightDeltaLimits {
            unit_m: 0.001,
            min_mm: 100,
            max_mm: -100,
        });
        let mut w = DetWriter::new();
        field.save(&mut w);
        let bytes = w.into_bytes().unwrap();
        let mut r = DetReader::new(&bytes, crate::state::DetReadLimits::DEFAULT).unwrap();
        assert!(HeightDeltaField::load(&mut r).is_err());
    }
}
