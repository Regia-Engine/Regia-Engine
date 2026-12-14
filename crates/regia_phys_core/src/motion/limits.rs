// SPDX-License-Identifier: MPL-2.0
//! Move limits every slide mover applies last: a world ceiling and play-area bounds.
//!
//! [`MoveLimits::clamp_move`] is the shared final step of [`super::TerrainWallSlide`] and
//! [`super::SweptSlide`]. It never moves a body further than its move: each limited coordinate is
//! clamped into the limit widened to include the start, so a body that starts outside a limit may
//! move back toward it but never further away, and a body inside is held at the limit.

use crate::float::{det_clamp, det_max, det_min};
use crate::hash::{Mix, StateHash};
use crate::linalg::Vec3;
use crate::state::{DetReader, DetState, DetStateError, DetWriter};

/// Play-area bounds on the body's position.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum BoundsRule {
    /// No bounds.
    #[default]
    None,
    /// Hold `x` in `[min[0], max[0]]` and `z` in `[min[1], max[1]]`.
    ClampXZ {
        /// Lower `x`, `z`.
        min: [f32; 2],
        /// Upper `x`, `z`.
        max: [f32; 2],
    },
}

/// The limits a slide applies after its own collision work.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MoveLimits {
    /// Highest `y` the top of the body may reach, or `None`.
    pub ceiling: Option<f32>,
    /// Play-area bounds, applied after the ceiling.
    pub bounds: BoundsRule,
}

impl MoveLimits {
    /// No limits.
    pub const NONE: Self = Self {
        ceiling: None,
        bounds: BoundsRule::None,
    };

    /// Clamp the move `start -> *end` of a body whose top is `top` above its position, then remove
    /// the velocity that points out of every limit the end now sits on. Returns whether a limit
    /// changed the end.
    ///
    /// Op order: the ceiling first (`hi = det_max(ceiling - top, start.y)`, `end.y = det_min(end.y,
    /// hi)`), then bounds on `x` then `z` (`lo = det_min(min, start)`, `hi = det_max(max, start)`,
    /// `det_clamp(end, lo, hi)`). A clamped axis keeps only the velocity pointing back inside
    /// (`det_min(v, 0)` at an upper limit, `det_max(v, 0)` at a lower one).
    pub fn clamp_move(&self, start: Vec3, end: &mut Vec3, velocity: &mut Vec3, top: f32) -> bool {
        let mut changed = false;
        if let Some(ceiling) = self.ceiling {
            let hi = det_max(ceiling - top, start.y);
            if end.y > hi {
                end.y = hi;
                velocity.y = det_min(velocity.y, 0.0);
                changed = true;
            }
        }
        if let BoundsRule::ClampXZ { min, max } = self.bounds {
            changed |= clamp_axis(&mut end.x, &mut velocity.x, start.x, min[0], max[0]);
            changed |= clamp_axis(&mut end.z, &mut velocity.z, start.z, min[1], max[1]);
        }
        changed
    }
}

fn clamp_axis(end: &mut f32, v: &mut f32, start: f32, min: f32, max: f32) -> bool {
    let lo = det_min(min, start);
    let hi = det_max(max, start);
    let c = det_clamp(*end, lo, hi);
    if c == *end {
        return false;
    }
    if c >= hi {
        *v = det_min(*v, 0.0);
    } else {
        *v = det_max(*v, 0.0);
    }
    *end = c;
    true
}

impl Default for MoveLimits {
    fn default() -> Self {
        Self::NONE
    }
}

impl StateHash for MoveLimits {
    fn hash_into(&self, mix: &mut Mix) {
        match self.ceiling {
            None => mix.u64(0),
            Some(c) => {
                mix.u64(1);
                c.hash_into(mix);
            }
        }
        match self.bounds {
            BoundsRule::None => mix.u64(0),
            BoundsRule::ClampXZ { min, max } => {
                mix.u64(1);
                min.hash_into(mix);
                max.hash_into(mix);
            }
        }
    }
}

impl DetState for MoveLimits {
    const STATE_TAG: [u8; 8] = *b"mvlimit\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        match self.ceiling {
            None => w.u8(0),
            Some(c) => {
                w.u8(1);
                w.f32(c);
            }
        }
        match self.bounds {
            BoundsRule::None => w.u8(0),
            BoundsRule::ClampXZ { min, max } => {
                w.u8(1);
                for v in [min[0], min[1], max[0], max[1]] {
                    w.f32(v);
                }
            }
        }
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let ceiling = match r.u8()? {
            0 => None,
            1 => Some(r.f32()?),
            t => {
                return Err(DetStateError::bad_value(format_args!(
                    "move limits ceiling tag {t}"
                )));
            }
        };
        let bounds = match r.u8()? {
            0 => BoundsRule::None,
            1 => {
                let (a, b, c, d) = (r.f32()?, r.f32()?, r.f32()?, r.f32()?);
                BoundsRule::ClampXZ {
                    min: [a, b],
                    max: [c, d],
                }
            }
            t => {
                return Err(DetStateError::bad_value(format_args!(
                    "move limits bounds tag {t}"
                )));
            }
        };
        Ok(Self { ceiling, bounds })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ceiling_holds_the_top_and_drops_rising_speed() {
        let limits = MoveLimits {
            ceiling: Some(3.0),
            bounds: BoundsRule::None,
        };
        let mut end = Vec3::new(1.0, 2.5, 0.0);
        let mut v = Vec3::new(1.0, 4.0, 0.0);
        assert!(limits.clamp_move(Vec3::new(0.0, 1.0, 0.0), &mut end, &mut v, 1.0));
        assert_eq!(end, Vec3::new(1.0, 2.0, 0.0));
        assert_eq!(v, Vec3::new(1.0, 0.0, 0.0));
    }

    #[test]
    fn bounds_never_pull_a_body_that_starts_outside() {
        let limits = MoveLimits {
            ceiling: None,
            bounds: BoundsRule::ClampXZ {
                min: [-10.0, -10.0],
                max: [10.0, 10.0],
            },
        };
        let start = Vec3::new(12.0, 0.0, 0.0);
        let mut end = Vec3::new(12.5, 0.0, 11.0);
        let mut v = Vec3::new(30.0, 0.0, 60.0);
        assert!(limits.clamp_move(start, &mut end, &mut v, 0.0));
        assert_eq!(end, Vec3::new(12.0, 0.0, 10.0));
        assert_eq!(v, Vec3::new(0.0, 0.0, 0.0));
        // Moving back in is allowed.
        let mut end = Vec3::new(11.0, 0.0, 0.0);
        let mut v = Vec3::new(-60.0, 0.0, 0.0);
        assert!(!limits.clamp_move(start, &mut end, &mut v, 0.0));
        assert_eq!(end.x, 11.0);
    }
}
