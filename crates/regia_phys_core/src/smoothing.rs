// SPDX-License-Identifier: MPL-2.0
//! [`CorrectionSmoother`]: hides small prediction corrections of predicted bodies by bleeding the
//! error off over a short time, and snaps (and counts) large ones (ADR-14330).
//!
//! When a client's rollback moves a predicted body, its simulated pose jumps. Drawing the jump makes
//! the body pop; drawing the old pose forever makes it lag. The smoother keeps, per entity, the
//! difference between the pose on screen and the corrected simulated pose and shrinks it linearly to
//! zero over [`SmoothingSettings::blend_seconds`]. An error larger than
//! [`SmoothingSettings::snap_distance`] (or a rotation error past
//! [`SmoothingSettings::snap_rotation_dot`]) is not hidden: the body snaps and the snap is counted.
//! Frequent snaps mean the prediction is wrong, so more than
//! [`SmoothingSettings::snap_budget`] snaps inside [`SmoothingSettings::budget_seconds`] raises
//! [`SmoothingStats::over_budget`] (the defaults: 30 per minute).
//!
//! **Presentation only.** The smoother reads simulated poses and returns poses to draw. It has no
//! [`crate::state::DetState`] or [`crate::hash::StateHash`]: it is never saved, never hashed, and no
//! simulated value is computed from it, so a run with smoothing and one without hash identically.
//!
//! ```
//! use regia_phys_core::smoothing::{Correction, CorrectionSmoother, SmoothingSettings};
//! use regia_phys_core::linalg::Transform;
//! use regia_phys_core::Vec3;
//!
//! let mut s = CorrectionSmoother::new(SmoothingSettings::default()).unwrap();
//! let shown = Transform::from_translation(Vec3::new(0.3, 0.0, 0.0));
//! let corrected = Transform::IDENTITY;
//! assert_eq!(s.correct(1, shown, corrected), Correction::Smoothed);
//! assert_eq!(s.display(1, corrected).p.x, 0.3); // no pop on the correction frame
//! s.advance(0.075);
//! assert!((s.display(1, corrected).p.x - 0.15).abs() < 1e-6); // half bled off
//! s.advance(0.075);
//! assert_eq!(s.display(1, corrected), corrected);
//! ```

use std::collections::{BTreeMap, VecDeque};

use crate::linalg::{Quaternion, Transform, Vec3};

/// Smoothing settings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SmoothingSettings {
    /// Position errors longer than this (metres) snap. Default 0.75.
    pub snap_distance: f32,
    /// Seconds a smoothed error takes to bleed off. Default 0.150; 0 snaps every correction without
    /// counting it.
    pub blend_seconds: f32,
    /// Rotation errors whose quaternion scalar part `|s|` (the cosine of half the angle) is below this
    /// snap. Default `0.707_106_77` (a 90 degree error); 0 never snaps on rotation.
    pub snap_rotation_dot: f32,
    /// Snaps allowed inside the budget window before [`SmoothingStats::over_budget`]. Default 30.
    pub snap_budget: u32,
    /// The budget window in seconds. Default 60.
    pub budget_seconds: f32,
}

impl Default for SmoothingSettings {
    fn default() -> Self {
        Self {
            snap_distance: 0.75,
            blend_seconds: 0.150,
            snap_rotation_dot: 0.707_106_77,
            snap_budget: 30,
            budget_seconds: 60.0,
        }
    }
}

impl SmoothingSettings {
    fn is_valid(&self) -> bool {
        let nonneg = |v: f32| v.is_finite() && v >= 0.0;
        nonneg(self.snap_distance)
            && nonneg(self.blend_seconds)
            && nonneg(self.snap_rotation_dot)
            && self.snap_rotation_dot <= 1.0
            && self.budget_seconds.is_finite()
            && self.budget_seconds > 0.0
    }
}

/// What [`CorrectionSmoother::correct`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Correction {
    /// The corrected pose equals the shown pose; nothing to hide.
    None,
    /// The error is hidden and will bleed off.
    Smoothed,
    /// The error was too large and the body snapped (counted).
    Snapped,
}

/// Counters for overlays, logs and agent checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SmoothingStats {
    /// Entities with an error still bleeding off.
    pub active: usize,
    /// Corrections smoothed since the smoother was made.
    pub total_smoothed: u64,
    /// Snaps since the smoother was made.
    pub total_snaps: u64,
    /// Snaps inside the current budget window.
    pub snaps_in_window: u32,
    /// Whether `snaps_in_window` is over [`SmoothingSettings::snap_budget`]: the prediction is wrong.
    pub over_budget: bool,
}

/// An error being bled off.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Offset {
    p: Vec3,
    q: Quaternion,
    remaining: f32,
    duration: f32,
}

/// Per-entity correction smoothing. See the [module docs](self).
#[derive(Debug, Clone)]
pub struct CorrectionSmoother {
    settings: SmoothingSettings,
    offsets: BTreeMap<u64, Offset>,
    /// Presentation clock in microseconds, advanced by [`CorrectionSmoother::advance`].
    clock_us: u64,
    /// Clock of each snap inside the budget window, oldest first.
    snaps: VecDeque<u64>,
    total_smoothed: u64,
    total_snaps: u64,
}

/// Seconds to whole microseconds (non-finite or negative is 0).
fn micros(seconds: f32) -> u64 {
    if seconds.is_finite() && seconds > 0.0 {
        (f64::from(seconds) * 1.0e6) as u64
    } else {
        0
    }
}

impl CorrectionSmoother {
    /// A smoother; `None` when a setting is negative or not finite, `snap_rotation_dot` is over 1 or
    /// `budget_seconds` is 0.
    pub fn new(settings: SmoothingSettings) -> Option<Self> {
        settings.is_valid().then(|| Self {
            settings,
            offsets: BTreeMap::new(),
            clock_us: 0,
            snaps: VecDeque::new(),
            total_smoothed: 0,
            total_snaps: 0,
        })
    }

    /// The settings.
    pub const fn settings(&self) -> SmoothingSettings {
        self.settings
    }

    /// A correction of entity `id`: `shown` is the pose drawn last frame ([`CorrectionSmoother::display`]
    /// of the old simulated pose), `corrected` the simulated pose after the rollback.
    pub fn correct(&mut self, id: u64, shown: Transform, corrected: Transform) -> Correction {
        self.correct_with_blend(id, shown, corrected, self.settings.blend_seconds)
    }

    /// Like [`CorrectionSmoother::correct`], using `blend_seconds` for this correction's fade-out
    /// duration (ADR-16727: lets mid-tier snap-and-blend corrections use a distinct blend scale).
    /// Non-finite or non-positive durations snap without counting as a budget snap, matching
    /// `SmoothingSettings::blend_seconds == 0.0`.
    pub fn correct_with_blend(
        &mut self,
        id: u64,
        shown: Transform,
        corrected: Transform,
        blend_seconds: f32,
    ) -> Correction {
        let p = shown.p - corrected.p;
        let mut q = shown.q.mul_quat(corrected.q.conjugate()).normalize();
        if q.s < 0.0 {
            q = Quaternion::new(-q.v, -q.s);
        }
        if p.length_squared() == 0.0 && q.v.length_squared() == 0.0 {
            self.offsets.remove(&id);
            return Correction::None;
        }
        let limit = self.settings.snap_distance;
        if p.length_squared() > limit * limit || q.s < self.settings.snap_rotation_dot {
            self.offsets.remove(&id);
            self.total_snaps += 1;
            self.snaps.push_back(self.clock_us);
            return Correction::Snapped;
        }
        if !(blend_seconds.is_finite() && blend_seconds > 0.0) {
            self.offsets.remove(&id);
            return Correction::Smoothed;
        }
        self.total_smoothed += 1;
        self.offsets.insert(
            id,
            Offset {
                p,
                q,
                remaining: blend_seconds,
                duration: blend_seconds,
            },
        );
        Correction::Smoothed
    }

    /// Record a correction for `id` in the local frame of a moving parent body (ADR-16727).
    ///
    /// Both `shown` and `corrected` are converted into their respective parent frames
    /// (`parent_shown⁻¹ * shown` and `parent_corrected⁻¹ * corrected`) before storing the visual
    /// offset. Read the blended pose back through [`CorrectionSmoother::display_in_parent`] so the
    /// offset moves and rotates with the parent instead of dragging behind in world space.
    pub fn correct_in_parent(
        &mut self,
        id: u64,
        parent_shown: Transform,
        shown: Transform,
        parent_corrected: Transform,
        corrected: Transform,
    ) -> Correction {
        let local_shown = parent_shown.inv_mul(shown);
        let local_corrected = parent_corrected.inv_mul(corrected);
        self.correct(id, local_shown, local_corrected)
    }

    /// Advance the presentation clock by `dt` seconds (a frame's time, not a tick's): every error
    /// shrinks, finished ones are dropped, and snaps older than the budget window leave it.
    pub fn advance(&mut self, dt: f32) {
        let _span = tracing::trace_span!(
            "correction_smoother_advance",
            entities = self.offsets.len(),
            snaps = self.snaps.len()
        )
        .entered();
        let dt = if dt.is_finite() && dt > 0.0 { dt } else { 0.0 };
        self.clock_us = self.clock_us.saturating_add(micros(dt));
        self.offsets.retain(|_, o| {
            o.remaining -= dt;
            o.remaining > 0.0
        });
        let window = micros(self.settings.budget_seconds);
        while self
            .snaps
            .front()
            .is_some_and(|&t| self.clock_us.saturating_sub(t) >= window)
        {
            self.snaps.pop_front();
        }
    }

    /// The pose to draw for entity `id` whose simulated pose is `sim`.
    pub fn display(&self, id: u64, sim: Transform) -> Transform {
        let Some(o) = self.offsets.get(&id) else {
            return sim;
        };
        let w = o.remaining / o.duration;
        let k = 1.0 - w;
        let q = Quaternion::new(o.q.v.scale(w), k + w * o.q.s).normalize();
        Transform {
            p: sim.p + o.p.scale(w),
            q: q.mul_quat(sim.q).normalize(),
        }
    }

    /// The pose to draw for entity `id` riding on a moving `parent` body, pairing with
    /// [`CorrectionSmoother::correct_in_parent`] (ADR-16727).
    pub fn display_in_parent(&self, id: u64, parent: Transform, sim: Transform) -> Transform {
        if !self.offsets.contains_key(&id) {
            return sim;
        }
        let local_sim = parent.inv_mul(sim);
        let local_display = self.display(id, local_sim);
        parent.mul_transform(local_display)
    }

    /// The position error still shown for `id` (zero when none).
    pub fn offset(&self, id: u64) -> Vec3 {
        self.offsets
            .get(&id)
            .map_or(Vec3::ZERO, |o| o.p.scale(o.remaining / o.duration))
    }

    /// Shorten the position error still shown for `id` by up to `meters` at once, on top of what
    /// [`CorrectionSmoother::advance`] bleeds off. The rest keeps closing at the speed it had, but in
    /// no less than [`SmoothingSettings::blend_seconds`] (or the time it had left, when that is
    /// shorter). The rotation shown now does not change. Non-finite and non-positive lengths do nothing.
    pub fn shorten(&mut self, id: u64, meters: f32) {
        let base = self.settings.blend_seconds;
        let Some(o) = self.offsets.get_mut(&id) else {
            return;
        };
        let w = o.remaining / o.duration;
        let shown = o.p.scale(w);
        let length = shown.length();
        if !(meters.is_finite() && meters > 0.0 && length > 0.0) {
            return;
        }
        let keep = if meters < length {
            1.0 - meters / length
        } else {
            0.0
        };
        let floor = if o.remaining < base { o.remaining } else { base };
        let scaled = o.remaining * keep;
        let remaining = if scaled > floor { scaled } else { floor };
        if remaining <= 0.0 {
            self.offsets.remove(&id);
            return;
        }
        *o = Offset {
            p: shown.scale(keep),
            q: Quaternion::new(o.q.v.scale(w), (1.0 - w) + w * o.q.s).normalize(),
            remaining,
            duration: remaining,
        };
    }

    /// Forget entity `id` (despawned).
    pub fn remove(&mut self, id: u64) {
        self.offsets.remove(&id);
    }

    /// Forget every error (a hard resync); the counters are kept.
    pub fn clear(&mut self) {
        self.offsets.clear();
    }

    /// The counters.
    pub fn stats(&self) -> SmoothingStats {
        let snaps_in_window = u32::try_from(self.snaps.len()).unwrap_or(u32::MAX);
        SmoothingStats {
            active: self.offsets.len(),
            total_smoothed: self.total_smoothed,
            total_snaps: self.total_snaps,
            snaps_in_window,
            over_budget: snaps_in_window > self.settings.snap_budget,
        }
    }
}

/// Interpolate a child body's pose between two snapshots `(parent_a, child_a)` and
/// `(parent_b, child_b)` in the parent body's local frame, then transform into `parent_now`
/// (ADR-16727).
///
/// `alpha` is clamped to `[0.0, 1.0]` (non-finite values fall back to `0.0`). Rotation uses
/// shortest-arc normalized linear interpolation so bodies riding on a moving or turning parent
/// stay locked to the parent's surface without chord sag.
pub fn interpolate_in_parent(
    parent_a: Transform,
    child_a: Transform,
    parent_b: Transform,
    child_b: Transform,
    parent_now: Transform,
    alpha: f32,
) -> Transform {
    let t = if alpha.is_finite() {
        crate::float::det_clamp(alpha, 0.0, 1.0)
    } else {
        0.0
    };
    let local_a = parent_a.inv_mul(child_a);
    let local_b = parent_b.inv_mul(child_b);
    let p = Vec3::lerp(local_a.p, local_b.p, t);
    let mut qb = local_b.q;
    if local_a.q.dot(qb) < 0.0 {
        qb = Quaternion::new(-qb.v, -qb.s);
    }
    let k = 1.0 - t;
    let q = Quaternion::new(local_a.q.v.scale(k) + qb.v.scale(t), local_a.q.s * k + qb.s * t).normalize();
    parent_now.mul_transform(Transform::new(p, q))
}

#[cfg(test)]
mod tests;
