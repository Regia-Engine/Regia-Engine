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
        if self.settings.blend_seconds <= 0.0 {
            self.offsets.remove(&id);
            return Correction::Smoothed;
        }
        self.total_smoothed += 1;
        self.offsets.insert(
            id,
            Offset {
                p,
                q,
                remaining: self.settings.blend_seconds,
            },
        );
        Correction::Smoothed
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
        let w = o.remaining / self.settings.blend_seconds;
        let k = 1.0 - w;
        let q = Quaternion::new(o.q.v.scale(w), k + w * o.q.s).normalize();
        Transform {
            p: sim.p + o.p.scale(w),
            q: q.mul_quat(sim.q).normalize(),
        }
    }

    /// The position error still shown for `id` (zero when none).
    pub fn offset(&self, id: u64) -> Vec3 {
        self.offsets.get(&id).map_or(Vec3::ZERO, |o| {
            o.p.scale(o.remaining / self.settings.blend_seconds)
        })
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

#[cfg(test)]
mod tests;
