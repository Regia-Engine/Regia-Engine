// SPDX-License-Identifier: MPL-2.0
//! The terrain wall slide: a body whose move would climb a slope steeper than a wall is stopped at
//! the wall and its remaining move is redirected along it (ADR-14467).
//!
//! [`terrain_wall_slide`] runs after a body's integrator step. When the floor under the proposed end
//! is a wall (its normal's `y` is below [`TerrainWallParams::wall_normal_y`]) that the body is moving
//! into, and that floor is higher than the body may cross into, the slide:
//!
//! 1. bisects the straight move for the last point whose floor is still crossable, and stops there;
//! 2. removes the velocity into the wall (reported as [`SlideOutcome::hit_speed`]), takes a rubbing
//!    loss along the face, and caps the horizontal speed;
//! 3. tries the rest of the move projected onto the wall plane ([`SlideBranch::Slide`]), allowing a
//!    climb of [`TerrainWallParams::slide_rise`] metres per metre slid;
//! 4. if that climbs too far (a crease where two walls meet), bends the move away from the wall by
//!    the smallest turn that stays on ground the body may stand on ([`SlideBranch::Turn`]);
//! 5. otherwise moves as far along the projected path as fits and rests there
//!    ([`SlideBranch::Crease`]), with [`CreaseRule`] deciding what happens to the speed it could not
//!    use.
//!
//! Every height comes from the [`SlideGround`]; the slide only compares them. The arithmetic is
//! plain `f32` in a fixed order with [`crate::linalg::sqrt`] and [`det_min`] / [`det_max`], so a
//! Strict step gives the same bits on every host.

use crate::float::{det_max, det_min};
use crate::geom::height::normal;
use crate::hash::{Mix, StateHash};
use crate::linalg::{Vec3, sqrt};
use crate::motion::{MoveLimits, SlideBody, SlideGround, SlideMover};
use crate::state::{DetReader, DetState, DetStateError, DetWriter};

/// What a slide does with the speed along the wall it could not use when it rests in a crease.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CreaseRule {
    /// Remove the part of the speed along the projected path that the body did not travel, so a
    /// body pinned in a crease does not keep a stored speed it cannot use (it would otherwise burst
    /// out at full speed the moment the crease lets go).
    #[default]
    DrainAlong,
    /// Keep the velocity left after the wall and rubbing steps, whether or not the body moved.
    KeepAlong,
}

impl CreaseRule {
    fn to_u8(self) -> u8 {
        match self {
            Self::DrainAlong => 0,
            Self::KeepAlong => 1,
        }
    }

    fn from_u8(v: u8) -> Result<Self, DetStateError> {
        match v {
            0 => Ok(Self::DrainAlong),
            1 => Ok(Self::KeepAlong),
            other => Err(DetStateError::bad_value(format_args!("crease rule {other}"))),
        }
    }
}

impl StateHash for CreaseRule {
    fn hash_into(&self, mix: &mut Mix) {
        self.to_u8().hash_into(mix);
    }
}

/// Tuning for [`terrain_wall_slide`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TerrainWallParams {
    /// A floor whose unit normal has `y` below this is a wall. `0.5` is a 60 degree slope.
    pub wall_normal_y: f32,
    /// Metres a slide may climb per metre slid along a wall (and per metre a turned move travels).
    pub slide_rise: f32,
    /// How hard a turned move bends away from the wall: at turn fraction `k` the move gains
    /// `k * slide_turn` of its length along the wall normal (and is scaled by
    /// `1 / (1 + (k * slide_turn)^2)`).
    pub slide_turn: f32,
    /// Speed lost along the face per metre per second of speed into the wall (a rubbing loss); `0`
    /// keeps the full speed along the face.
    pub along_face_loss: f32,
    /// Bisection steps for the wall stop, the turn search and the crease rest, in that order. Each
    /// step halves the interval: 16 steps resolve the move to 1/65536 of its length.
    pub bisect: [u8; 3],
    /// What the crease rest does with the speed it could not use.
    pub crease_rule: CreaseRule,
    /// Metres added to the crossable floor height before comparing a slide's floor to it, so a slide
    /// along level ground at exactly that height fits.
    pub limit_slack: f32,
    /// Extra slack per metre of floor height (a relative tolerance), so the comparison holds at large
    /// heights where `limit_slack` is below one rounding step.
    pub limit_rel: f32,
    /// Moves and speeds at or below this (metres, metres per second) count as zero: no turn search
    /// along a zero-length slide and no rubbing loss at zero speed.
    pub min_travel: f32,
}

impl TerrainWallParams {
    /// Neutral engine defaults: a 60 degree wall, slides that never climb and never lose speed to
    /// rubbing, a 45 degree turn at full bend, 16 bisection steps throughout, and
    /// [`CreaseRule::DrainAlong`] so stored speed matches the speed a pinned body can use.
    pub const REGIA: TerrainWallParams = TerrainWallParams {
        wall_normal_y: 0.5,
        slide_rise: 0.0,
        slide_turn: 1.0,
        along_face_loss: 0.0,
        bisect: [16, 16, 16],
        crease_rule: CreaseRule::DrainAlong,
        limit_slack: 1e-4,
        limit_rel: 4.0 * f32::EPSILON,
        min_travel: 1e-6,
    };
}

impl Default for TerrainWallParams {
    #[inline]
    fn default() -> Self {
        Self::REGIA
    }
}

impl StateHash for TerrainWallParams {
    fn hash_into(&self, mix: &mut Mix) {
        self.wall_normal_y.hash_into(mix);
        self.slide_rise.hash_into(mix);
        self.slide_turn.hash_into(mix);
        self.along_face_loss.hash_into(mix);
        self.bisect.hash_into(mix);
        self.crease_rule.hash_into(mix);
        self.limit_slack.hash_into(mix);
        self.limit_rel.hash_into(mix);
        self.min_travel.hash_into(mix);
    }
}

impl DetState for TerrainWallParams {
    const STATE_TAG: [u8; 8] = *b"twallp\0\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.f32(self.wall_normal_y);
        w.f32(self.slide_rise);
        w.f32(self.slide_turn);
        w.f32(self.along_face_loss);
        for b in self.bisect {
            w.u8(b);
        }
        w.u8(self.crease_rule.to_u8());
        w.f32(self.limit_slack);
        w.f32(self.limit_rel);
        w.f32(self.min_travel);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            wall_normal_y: r.f32()?,
            slide_rise: r.f32()?,
            slide_turn: r.f32()?,
            along_face_loss: r.f32()?,
            bisect: [r.u8()?, r.u8()?, r.u8()?],
            crease_rule: CreaseRule::from_u8(r.u8()?)?,
            limit_slack: r.f32()?,
            limit_rel: r.f32()?,
            min_travel: r.f32()?,
        })
    }
}

/// Which path a [`terrain_wall_slide`] took.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SlideBranch {
    /// No wall stopped the move; position and velocity are unchanged.
    #[default]
    Clear,
    /// The rest of the move slid along the wall plane.
    Slide,
    /// The slide climbed too far; the move bent away from the wall onto standable ground.
    Turn,
    /// Neither fit; the body moved as far along the wall as it could and rests there.
    Crease,
}

/// What a [`terrain_wall_slide`] did, and the floor under the body's final position.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SlideOutcome {
    /// Speed into the wall that was removed, metres per second (`0` when no wall stopped the move).
    pub hit_speed: f32,
    /// Floor height under the final position (after-motion rule from the start).
    pub floor: f32,
    /// Floor gradient `(dh/dx, dh/dz)` under the final position.
    pub gradient: [f32; 2],
    /// Body-tilt gradient under the final position.
    pub tilt: [f32; 2],
    /// The path taken.
    pub branch: SlideBranch,
}

impl StateHash for SlideOutcome {
    fn hash_into(&self, mix: &mut Mix) {
        self.hit_speed.hash_into(mix);
        self.floor.hash_into(mix);
        self.gradient.hash_into(mix);
        self.tilt.hash_into(mix);
        let branch: u8 = match self.branch {
            SlideBranch::Clear => 0,
            SlideBranch::Slide => 1,
            SlideBranch::Turn => 2,
            SlideBranch::Crease => 3,
        };
        branch.hash_into(mix);
    }
}

/// Stop `body`'s move at a terrain wall and redirect the rest of it (see the module docs).
///
/// `body.start` is where the tick began and `body.position` where the integrator put the body; on
/// return `position` (`x` and `z` only; `y` is never changed) and `velocity` (`x` and `z` only) are
/// rewritten when a wall stopped the move. The crossable floor is the floor under `body.start`, or
/// `body.rest` when that is higher. A body moving along or away from the wall is never stopped.
pub fn terrain_wall_slide<G: SlideGround + ?Sized>(
    ground: &G,
    body: &mut SlideBody,
    params: &TerrainWallParams,
) -> SlideOutcome {
    let start = body.start;
    let from = start.to_array();
    let mut pos = body.position;
    let mut v = body.velocity;
    let (mut height, mut grad, mut tilt) = ground.floor_and_tilt_after_motion(from, pos.to_array());
    let mut hit_speed = 0.0f32;
    let mut branch = SlideBranch::Clear;
    let wall = normal(grad);
    if wall[1] < params.wall_normal_y && grad[0] * v.x + grad[1] * v.z > 0.0 {
        let floor_here = ground.floor(from).0;
        let floor_limit = match body.rest {
            Some(rest) => det_max(floor_here, rest),
            None => floor_here,
        };
        if height > floor_limit {
            let (dx, dz) = (pos.x - start.x, pos.z - start.z);
            let (mut lo, mut hi) = (0.0f32, 1.0f32);
            for _ in 0..params.bisect[0] {
                let t = (lo + hi) * 0.5;
                let q = [start.x + dx * t, pos.y, start.z + dz * t];
                if ground.floor_height_after_motion(from, q) <= floor_limit {
                    lo = t;
                } else {
                    hi = t;
                }
            }
            pos.x = start.x + dx * lo;
            pos.z = start.z + dz * lo;

            let across = sqrt(wall[0] * wall[0] + wall[2] * wall[2]);
            let (nx, nz) = (wall[0] / across, wall[2] / across);
            let into_wall = v.x * nx + v.z * nz;
            hit_speed = det_max(-into_wall, 0.0);
            v.x -= nx * into_wall;
            v.z -= nz * into_wall;
            let along = sqrt(v.x * v.x + v.z * v.z);
            if along > params.min_travel && hit_speed > 0.0 {
                let keep = 1.0 - det_min(params.along_face_loss * hit_speed, along) / along;
                v.x *= keep;
                v.z *= keep;
            }
            let cap = body.speed_cap;
            let flat = sqrt(v.x * v.x + v.z * v.z);
            if flat > cap {
                v.x *= cap / flat;
                v.z *= cap / flat;
            }

            let (tx, tz) = (dx * (1.0 - lo), dz * (1.0 - lo));
            let normal_travel = tx * nx + tz * nz;
            let (tx, tz) = (tx - nx * normal_travel, tz - nz * normal_travel);
            let base = pos;
            let slide = Vec3::new(base.x + tx, base.y, base.z + tz);
            let slide_limit = floor_limit + params.limit_slack + params.limit_rel * floor_limit.abs();
            let len = sqrt(tx * tx + tz * tz);
            let climb = params.slide_rise * len;
            let fits = |q: Vec3, t: f32| {
                ground.floor_height_after_motion(from, q.to_array()) <= slide_limit + climb * t
            };
            let ground_limit = floor_here + params.limit_slack;
            let fits_ground = |q: Vec3| {
                let (sx, sz) = (q.x - base.x, q.z - base.z);
                let travel = sqrt(sx * sx + sz * sz);
                ground.floor_height_after_motion(from, q.to_array())
                    <= ground_limit + params.slide_rise * travel
            };
            let turned_motion = |k: f32| {
                let out = k * params.slide_turn;
                let scale = 1.0 / (1.0 + out * out);
                ((tx + nx * out * len) * scale, (tz + nz * out * len) * scale)
            };
            let turned = |k: f32| {
                let (sx, sz) = turned_motion(k);
                Vec3::new(base.x + sx, base.y, base.z + sz)
            };

            if fits(slide, 1.0) {
                pos = slide;
                branch = SlideBranch::Slide;
            } else if len > params.min_travel && fits_ground(turned(1.0)) {
                let (mut lo, mut hi) = (0.0f32, 1.0f32);
                for _ in 0..params.bisect[1] {
                    let k = (lo + hi) * 0.5;
                    if fits_ground(turned(k)) {
                        hi = k;
                    } else {
                        lo = k;
                    }
                }
                let next = turned(hi);
                let (sx, sz) = turned_motion(hi);
                let along = (v.x * tx + v.z * tz) / (len * len);
                v.x = sx * along;
                v.z = sz * along;
                pos = next;
                branch = SlideBranch::Turn;
            } else {
                let (mut lo, mut hi) = (0.0f32, 1.0f32);
                for _ in 0..params.bisect[2] {
                    let t = (lo + hi) * 0.5;
                    let q = Vec3::new(base.x + tx * t, base.y, base.z + tz * t);
                    if fits(q, t) {
                        lo = t;
                    } else {
                        hi = t;
                    }
                }
                pos.x += tx * lo;
                pos.z += tz * lo;
                if params.crease_rule == CreaseRule::DrainAlong && len > params.min_travel {
                    let (ux, uz) = (tx / len, tz / len);
                    let along = v.x * ux + v.z * uz;
                    if along > 0.0 {
                        let lost = along * (1.0 - lo);
                        v.x -= ux * lost;
                        v.z -= uz * lost;
                    }
                }
                branch = SlideBranch::Crease;
            }
            (height, grad, tilt) = ground.floor_and_tilt_after_motion(from, pos.to_array());
        }
    }
    body.position = pos;
    body.velocity = v;
    SlideOutcome {
        hit_speed,
        floor: height,
        gradient: grad,
        tilt,
        branch,
    }
}

/// The terrain wall [`SlideMover`]: [`terrain_wall_slide`] with fixed [`TerrainWallParams`], then
/// the shared [`MoveLimits`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TerrainWallSlide {
    /// The slide's tuning.
    pub params: TerrainWallParams,
    /// Ceiling and play-area bounds applied after the slide ([`MoveLimits::clamp_move`]).
    pub limits: MoveLimits,
    /// Height of the body's top above its position, for the ceiling.
    pub body_top: f32,
}

impl SlideMover for TerrainWallSlide {
    fn slide<G: SlideGround + ?Sized>(&mut self, ground: &G, body: &mut SlideBody) -> SlideOutcome {
        let mut out = terrain_wall_slide(ground, body, &self.params);
        let mut end = body.position;
        if self
            .limits
            .clamp_move(body.start, &mut end, &mut body.velocity, self.body_top)
        {
            body.position = end;
            (out.floor, out.gradient, out.tilt) =
                ground.floor_and_tilt_after_motion(body.start.to_array(), end.to_array());
        }
        out
    }
}

impl StateHash for TerrainWallSlide {
    fn hash_into(&self, mix: &mut Mix) {
        self.params.hash_into(mix);
        // Limits and top fold only when set, so a limit-free slide hashes as its params alone.
        if self.limits != MoveLimits::NONE || self.body_top != 0.0 {
            self.limits.hash_into(mix);
            self.body_top.hash_into(mix);
        }
    }
}

impl DetState for TerrainWallSlide {
    const STATE_TAG: [u8; 8] = *b"twslide\0";
    const STATE_VERSION: u32 = 2;

    fn save(&self, w: &mut DetWriter) {
        self.params.save(w);
        self.limits.save(w);
        w.f32(self.body_top);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            params: TerrainWallParams::load(r)?,
            limits: MoveLimits::load(r)?,
            body_top: r.f32()?,
        })
    }
}
