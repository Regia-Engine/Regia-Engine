// SPDX-License-Identifier: MPL-2.0
//! The collision seam of the walker: [`DetMover`], and two movers over a height function.

use crate::float::{det_clamp, det_max};
use crate::math;

/// Height tolerance of the movers' ground tests, metres (the framework stub's 1e-4).
const EPS: f32 = 1.0e-4;

/// Sample distance of the movers' ground normal, metres (the framework stub's 0.05).
const NORMAL_SAMPLE: f32 = 0.05;

/// Where one capsule move ended and what it touched.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MoveOutcome {
    /// The capsule centre after the move.
    pub pos: [f32; 3],
    /// Standing on walkable ground after the move.
    pub grounded: bool,
    /// The ground's unit normal under the capsule (`[0, 1, 0]` when there is none).
    pub ground_normal: [f32; 3],
    /// The ground's own velocity (a moving platform), m/s; the mover has already carried the capsule
    /// with it.
    pub ground_velocity: [f32; 3],
    /// The capsule's top hit a ceiling.
    pub ceiling_hit: bool,
}

/// The world's collision as the walker step needs it. An implementation must be a pure function of
/// its arguments and its own immutable data, follow the lockstep rules (ADR-8012 A-4), and allocate
/// nothing: it runs every tick for every walker.
///
/// The movers here ([`FlatMover`], [`HeightfieldMover`]) cover flat and height-function worlds;
/// `regia_world_geom`'s `walker_mover::GeomMover` (feature `stage_b`) runs the geometry capsule mover in
/// height bands (tunnels, ceilings, props).
pub trait DetMover {
    /// Moves a capsule of `radius` and `half_height` (centre at `pos`) by `delta`, resolving
    /// collisions. `max_slope` (radians) is the steepest ground that counts as a floor, `step_height`
    /// the highest rise stepped while standing, `snap` the drop a standing capsule sticks down over.
    #[expect(
        clippy::too_many_arguments,
        reason = "the framework's move_shape arguments, all scalars"
    )]
    fn move_capsule(
        &self,
        pos: [f32; 3],
        radius: f32,
        half_height: f32,
        delta: [f32; 3],
        max_slope: f32,
        step_height: f32,
        snap: f32,
    ) -> MoveOutcome;

    /// Whether a capsule centred at `pos` can rise by `rise` metres (a crouched walker standing up).
    /// The default says yes: a world without ceilings never refuses.
    fn has_headroom(&self, pos: [f32; 3], radius: f32, half_height: f32, rise: f32) -> bool {
        let _ = (pos, radius, half_height, rise);
        true
    }
}

impl<T: DetMover + ?Sized> DetMover for &T {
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
        (**self).move_capsule(pos, radius, half_height, delta, max_slope, step_height, snap)
    }

    fn has_headroom(&self, pos: [f32; 3], radius: f32, half_height: f32, rise: f32) -> bool {
        (**self).has_headroom(pos, radius, half_height, rise)
    }
}

/// An endless flat floor at `ground_y`, with an optional flat ceiling (a low corridor).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FlatMover {
    /// The floor's height, metres.
    pub ground_y: f32,
    /// The ceiling's height, metres, or `None` for open sky.
    pub ceiling_y: Option<f32>,
}

impl FlatMover {
    /// A floor at `ground_y` under open sky.
    pub const fn new(ground_y: f32) -> FlatMover {
        FlatMover {
            ground_y,
            ceiling_y: None,
        }
    }
}

impl DetMover for FlatMover {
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
        let ground = self.ground_y;
        let mut out = height_move(
            &|_, _| ground,
            pos,
            radius,
            half_height,
            delta,
            max_slope,
            step_height,
            snap,
        );
        if let Some(ceiling) = self.ceiling_y {
            let top = out.pos[1] + half_height + radius;
            if top > ceiling {
                out.pos[1] = det_max(ceiling - half_height - radius, pos[1]);
                out.ceiling_hit = true;
            }
        }
        out
    }

    fn has_headroom(&self, pos: [f32; 3], radius: f32, half_height: f32, rise: f32) -> bool {
        self.ceiling_y
            .is_none_or(|ceiling| pos[1] + half_height + radius + rise <= ceiling + EPS)
    }
}

/// Ground from a height function `h(x, z)` (metres), no ceilings: terrain, a stair, a ramp, a
/// procedural field. The function must follow the lockstep rules itself (trig through
/// [`crate::math`]).
///
/// The rules are the framework's `HeightFieldQuery` stub with two changes for lockstep games: the
/// ground normal takes, per axis, the gentler of the two one-sided slopes (so the edge of a step
/// reads as the flat ground on either side of it and never stalls a walker that may step it), and a
/// capsule standing on ground steeper than `max_slope` is not grounded and slides down it (its
/// downward move is projected onto the slope).
#[derive(Debug, Clone, Copy)]
pub struct HeightfieldMover<F> {
    height: F,
}

impl<F: Fn(f32, f32) -> f32> HeightfieldMover<F> {
    /// The mover over `height`.
    pub const fn new(height: F) -> Self {
        HeightfieldMover { height }
    }

    /// The ground height at `(x, z)`.
    pub fn height(&self, x: f32, z: f32) -> f32 {
        (self.height)(x, z)
    }

    /// The ground's unit normal at `(x, z)` (see the type docs for the slope rule).
    pub fn normal(&self, x: f32, z: f32) -> [f32; 3] {
        ground_normal(&self.height, x, z)
    }
}

impl<F: Fn(f32, f32) -> f32> DetMover for HeightfieldMover<F> {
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
        height_move(
            &self.height,
            pos,
            radius,
            half_height,
            delta,
            max_slope,
            step_height,
            snap,
        )
    }
}

/// The gentler of two one-sided slopes (minmod): 0 when they disagree in sign.
fn gentler(back: f32, forward: f32) -> f32 {
    if back * forward <= 0.0 {
        0.0
    } else if back.abs() < forward.abs() {
        back
    } else {
        forward
    }
}

fn ground_normal(height: &dyn Fn(f32, f32) -> f32, x: f32, z: f32) -> [f32; 3] {
    let e = NORMAL_SAMPLE;
    let h = height(x, z);
    let dhdx = gentler((h - height(x - e, z)) / e, (height(x + e, z) - h) / e);
    let dhdz = gentler((h - height(x, z - e)) / e, (height(x, z + e) - h) / e);
    let len = math::sqrt(dhdx * dhdx + 1.0 + dhdz * dhdz);
    if !(len.is_finite() && len > 0.0) {
        return [0.0, 1.0, 0.0];
    }
    [-dhdx / len, 1.0 / len, -dhdz / len]
}

#[expect(clippy::too_many_arguments, reason = "the move_capsule arguments")]
fn height_move(
    height: &dyn Fn(f32, f32) -> f32,
    pos: [f32; 3],
    radius: f32,
    half_height: f32,
    delta: [f32; 3],
    max_slope: f32,
    step_height: f32,
    snap: f32,
) -> MoveOutcome {
    let rest = |ground: f32| ground + radius + half_height;
    let min_floor_y = math::cos(det_clamp(max_slope, 0.0, core::f32::consts::FRAC_PI_2));
    let walkable = |n: [f32; 3]| n[1] >= min_floor_y - 1.0e-6;

    let ground_here = height(pos[0], pos[2]);
    let normal_here = ground_normal(height, pos[0], pos[2]);
    let resting = pos[1] <= rest(ground_here) + EPS;

    // A capsule on ground too steep to stand on slides: its move into the slope is projected onto it.
    let mut d = delta;
    if resting && !walkable(normal_here) {
        let n = normal_here;
        let into = d[0] * n[0] + d[1] * n[1] + d[2] * n[2];
        if into < 0.0 {
            d = [d[0] - n[0] * into, d[1] - n[1] * into, d[2] - n[2] * into];
        }
    }

    let target_x = pos[0] + d[0];
    let target_z = pos[2] + d[2];
    let ground_target = height(target_x, target_z);
    let above_target = pos[1] >= rest(ground_target) - EPS;
    let walkable_target = walkable(ground_normal(height, target_x, target_z));
    let steppable = ground_target - ground_here <= step_height + EPS;
    let horizontal_ok = above_target || (resting && walkable_target && steppable);

    let (x, z, ground) = if horizontal_ok {
        (target_x, target_z, ground_target)
    } else {
        (pos[0], pos[2], ground_here)
    };
    let floor = rest(ground);
    let normal = ground_normal(height, x, z);
    let target_y = pos[1] + d[1];
    let y = if target_y < floor || (resting && d[1] <= 0.0 && target_y - floor <= snap + EPS) {
        floor
    } else {
        target_y
    };
    let on_floor = y <= floor + EPS;
    let grounded = on_floor && walkable(normal);
    MoveOutcome {
        pos: [x, y, z],
        grounded,
        ground_normal: if on_floor { normal } else { [0.0, 1.0, 0.0] },
        ground_velocity: [0.0; 3],
        ceiling_hit: false,
    }
}
