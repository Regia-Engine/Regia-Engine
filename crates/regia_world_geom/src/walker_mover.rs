// SPDX-License-Identifier: MPL-2.0
//! The capsule mover as the lockstep walker's [`DetMover`].
//!
//! [`GeomMover`] lets `regia_detsim::walker::step` walk over a cooked world geometry: tunnels,
//! ceilings, stacked levels, props. The walker gives it a capsule centre and a displacement; it runs
//! [`move_capsule`] for the horizontal part (walls, steps, ledges, roofs, the stick-down) and owns
//! the vertical part the walker's integrator asks for:
//!
//! - standing (the feet at most [`STEP_SLACK_M`] over the floor and at most a step under it) and not rising: the capsule mover sticks
//!   the feet to the floor within `snap` (its `step_down_m`); a larger drop leaves the walker in the
//!   air at its height;
//! - in the air, or rising: the feet move by the vertical displacement; a floor above them lands
//!   the walker on it, and a ceiling under the head stops the rise (`ceiling_hit`);
//! - a floor steeper than `max_slope` is not ground: the walker stands on it but is not grounded,
//!   so it falls onto it again each tick (W-30's floors report normals, not a slide rule).
//!
//! The capsule's band is `feet .. feet + 2 * (half_height + radius)`. Every call is a pure function
//! of the geometry, the state and its arguments, allocates nothing, and uses the lockstep math.

use regia_detsim::float::det_clamp;
use regia_detsim::math;
use regia_detsim::walker::{DetMover, MoveOutcome};

use crate::WorldGeom;
use crate::mover::{CapsuleParams, STEP_SLACK_M, move_capsule};
use crate::query::GeomState;

/// The world geometry as a walker's mover. Borrow one per tick; it holds no state of its own.
#[derive(Clone, Copy, Debug)]
pub struct GeomMover<'a> {
    /// The cooked world geometry.
    pub geom: &'a WorldGeom,
    /// Its runtime state (open doors, cut holes).
    pub state: &'a GeomState,
    /// Longest substep of one move, metres (W-30's walker uses 0.2).
    pub substep_m: f32,
}

impl<'a> GeomMover<'a> {
    /// A mover over `geom` in `state` with 0.2 m substeps.
    pub const fn new(geom: &'a WorldGeom, state: &'a GeomState) -> Self {
        GeomMover {
            geom,
            state,
            substep_m: 0.2,
        }
    }
}

impl DetMover for GeomMover<'_> {
    fn move_capsule(
        &self,
        pos: [f32; 3],
        radius: f32,
        half_height: f32,
        delta: [f32; 3],
        max_slope: f32,
        step_height: f32,
        snap: f32,
    ) -> MoveOutcome {
        let height = 2.0 * (half_height + radius);
        let feet = [pos[0], pos[1] - half_height - radius, pos[2]];
        let params = CapsuleParams {
            radius_m: radius,
            height_m: height,
            step_up_m: step_height,
            step_down_m: snap,
            substep_m: self.substep_m,
        };
        let unmoved = MoveOutcome {
            pos,
            grounded: false,
            ground_normal: [0.0, 1.0, 0.0],
            ground_velocity: [0.0; 3],
            ceiling_hit: false,
        };
        if !(pos.iter().chain(delta.iter()).all(|v| v.is_finite()) && radius > 0.0 && height.is_finite()) {
            return unmoved;
        }
        let floor_here = self
            .geom
            .support(self.state, feet[0], feet[2], feet[1] + step_height + STEP_SLACK_M)
            .floor
            .y;
        // A floor over the feet by more than a step is the rock the body is in, not one it stands on:
        // that body takes the airborne branch below, which lands it on the floor.
        let standing =
            feet[1] <= floor_here + STEP_SLACK_M && floor_here <= feet[1] + step_height + STEP_SLACK_M;
        let stick = standing && delta[1] <= 0.0;
        let mv = move_capsule(self.geom, self.state, &params, feet, [delta[0], delta[2]], stick);
        let floor = mv.support.floor.y;
        let mut y = mv.feet[1];
        let mut on_floor = stick && !mv.airborne;
        let mut ceiling_hit = false;
        if !on_floor {
            y = feet[1] + delta[1];
            if y <= floor {
                y = floor;
                on_floor = true;
            }
            if let Some(ceiling) = mv.support.ceiling
                && delta[1] > 0.0
                && y + height > ceiling.y
            {
                y = if ceiling.y - height > feet[1] {
                    ceiling.y - height
                } else {
                    feet[1]
                };
                ceiling_hit = true;
            }
        }
        let n = mv.support.floor.normal;
        let min_floor_y = math::cos(det_clamp(max_slope, 0.0, core::f32::consts::FRAC_PI_2));
        let walkable = n[1] >= min_floor_y - 1.0e-6;
        MoveOutcome {
            pos: [mv.feet[0], y + half_height + radius, mv.feet[2]],
            grounded: on_floor && walkable,
            ground_normal: if on_floor { n } else { [0.0, 1.0, 0.0] },
            ground_velocity: [0.0; 3],
            ceiling_hit,
        }
    }

    fn has_headroom(&self, pos: [f32; 3], radius: f32, half_height: f32, rise: f32) -> bool {
        let feet = [pos[0], pos[1] - half_height - radius, pos[2]];
        let support = self
            .geom
            .support(self.state, feet[0], feet[2], feet[1] + STEP_SLACK_M);
        support
            .ceiling
            .is_none_or(|c| feet[1] + 2.0 * (half_height + radius) + rise <= c.y)
    }
}
