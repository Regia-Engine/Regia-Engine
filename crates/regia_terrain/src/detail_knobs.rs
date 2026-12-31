// SPDX-License-Identifier: MPL-2.0
//! Detail fade and the automatic triplanar slope of a photoreal terrain material
//! (ADR-16444).
//!
//! The knobs are [`crate::MaterialParams::detail_fade_start`], `detail_fade_end` and
//! `triplanar_auto_slope`. A shared [`TerrainDetailHandle`] holds them. The terrain draw
//! uploads a new generation at its next prepare. The host inserts that handle as
//! [`TerrainDetailControl`] so `terrain.detail` / `terrain.set_detail` reach the draw.

use regia_app::prelude::{Resource, bevy_ecs};

/// Distance fade and the slope where layers switch to triplanar sampling.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TerrainDetailKnobs {
    /// Meters where micro-normal detail is still fully on. `0..=20000`.
    pub detail_fade_start: f32,
    /// Meters where micro-normal detail has faded out. `0..=20000` and at least
    /// [`detail_fade_start`](Self::detail_fade_start). The terrain shader divides by
    /// `max(end - start, 1e-3)`, so equal distances still fade across that millimeter.
    pub detail_fade_end: f32,
    /// Radians from up where layers start the triplanar mix. `0 <= slope < π/2`.
    pub triplanar_auto_slope: f32,
}

impl Default for TerrainDetailKnobs {
    fn default() -> Self {
        Self {
            detail_fade_start: 60.0,
            detail_fade_end: 220.0,
            triplanar_auto_slope: 0.55,
        }
    }
}

/// Why [`TerrainDetailKnobs::check`] refused a value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerrainDetailReject {
    /// A fade distance is non-finite, outside `0..=20000`, or the end is before the start.
    Fade,
    /// The triplanar slope is non-finite or not in `0..π/2`.
    Slope,
}

impl TerrainDetailKnobs {
    /// The same ranges as [`crate::MaterialParams`] validation for these three fields.
    pub fn check(self) -> Result<(), TerrainDetailReject> {
        let fade_ok = |v: f32| v.is_finite() && (0.0..=20000.0).contains(&v);
        if !fade_ok(self.detail_fade_start)
            || !fade_ok(self.detail_fade_end)
            || self.detail_fade_end < self.detail_fade_start
        {
            return Err(TerrainDetailReject::Fade);
        }
        if !self.triplanar_auto_slope.is_finite()
            || self.triplanar_auto_slope < 0.0
            || self.triplanar_auto_slope >= std::f32::consts::FRAC_PI_2
        {
            return Err(TerrainDetailReject::Slope);
        }
        Ok(())
    }
}

/// Generation-counted copy of [`TerrainDetailKnobs`]. Generation 0 is the constructor default.
/// The draw's first material upload already uses those numbers, so a prepare does not write
/// them again until [`Self::set`] or a material install advances the generation.
#[derive(Debug, Clone, Default)]
pub struct TerrainDetailHandle(std::sync::Arc<std::sync::Mutex<(u64, TerrainDetailKnobs)>>);

impl TerrainDetailHandle {
    /// The knobs and their generation.
    #[must_use]
    pub fn get(&self) -> (u64, TerrainDetailKnobs) {
        *self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Stores `knobs` and bumps the generation. The draw uploads on its next prepare.
    pub fn set(&self, knobs: TerrainDetailKnobs) -> u64 {
        let mut guard = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.0 = guard.0.wrapping_add(1);
        guard.1 = knobs;
        guard.0
    }
}

/// The ECS resource a host inserts with its terrain draw's [`TerrainDetailHandle`]
/// (`TerrainSharedDraw::detail_handle` or `TerrainGpu::detail_handle`).
#[derive(Resource, Debug, Clone, Default)]
pub struct TerrainDetailControl(pub TerrainDetailHandle);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_is_generation_zero_and_a_set_bumps_it() {
        let handle = TerrainDetailHandle::default();
        let (generation, knobs) = handle.get();
        assert_eq!(generation, 0);
        assert_eq!(knobs, TerrainDetailKnobs::default());
        assert!(knobs.check().is_ok());
        let next = handle.set(TerrainDetailKnobs {
            detail_fade_start: 10.0,
            detail_fade_end: 40.0,
            triplanar_auto_slope: 0.8,
        });
        assert_eq!(next, 1);
        assert_eq!(handle.get().1.detail_fade_end, 40.0);
    }

    #[test]
    fn fade_and_slope_ranges_match_the_material() {
        let knobs = TerrainDetailKnobs {
            detail_fade_end: 10.0,
            ..TerrainDetailKnobs::default()
        };
        assert_eq!(knobs.check(), Err(TerrainDetailReject::Fade));
        let knobs = TerrainDetailKnobs {
            triplanar_auto_slope: std::f32::consts::FRAC_PI_2,
            ..TerrainDetailKnobs::default()
        };
        assert_eq!(knobs.check(), Err(TerrainDetailReject::Slope));
        let knobs = TerrainDetailKnobs {
            triplanar_auto_slope: f32::NAN,
            ..TerrainDetailKnobs::default()
        };
        assert_eq!(knobs.check(), Err(TerrainDetailReject::Slope));
    }
}
