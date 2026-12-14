// SPDX-License-Identifier: MPL-2.0
//! Ballistic arcs against the ground: the landing check of a falling body, a thrown arc's
//! predicted impact, one live step of that arc, and the shell burst test (ADR-14919).
//!
//! Each query that reads the ground takes a [`GroundRule`] and a [`FloorQuery`]:
//! [`GroundRule::Layered`] (the engine's choice) asks [`FloorQuery::floor_under`] at the body's own
//! height, so an arc over a passage lands on the passage floor and an arc over a deck lands on the
//! deck; [`GroundRule::RawGrid`] asks [`FloorQuery::raw_ground`], the bare heightfield, which a
//! lockstep game whose checksums already depend on it keeps (a body over a passage then "lands" on
//! the ground above it).
//!
//! Every tuned number is a parameter; the `compat_fixture()` constructors hold fixture values
//! (one partner game's numbers) for the contract tests and for hosts that want those answers.

use regia_phys_core::query::floor::{FloorQuery, GroundRule};

use super::{map_g, step_debris};

/// The ground height under `pos` by `rule`, or `none_y` where the query has no floor.
#[inline]
pub fn ground_y<Q: FloorQuery + ?Sized>(floor: &Q, pos: [f32; 3], rule: GroundRule, none_y: f32) -> f32 {
    floor
        .floor_with_rule([pos[0], pos[2]], pos[1], rule)
        .map_or(none_y, |sample| sample.y)
}

/// The landing band and the sink speed of a falling body for [`ballistic_landing`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LandingParams {
    /// A body this far above the floor or less can land, meters.
    pub band_m: f32,
    /// A body sinking faster than this does not land yet, m/s (positive down).
    pub sink_m_s: f32,
}

impl LandingParams {
    /// Fixture values: a 0.35 m band and a 4 m/s sink (a falling body under a canopy). One partner
    /// game's numbers; not a default.
    #[must_use]
    pub const fn compat_fixture() -> Self {
        Self {
            band_m: 0.35,
            sink_m_s: 4.0,
        }
    }

    /// Fixture values: the 0.35 m band with a 1.5 m/s sink (a body on a thrust pack). One partner
    /// game's numbers; not a default.
    #[must_use]
    pub const fn compat_fixture_thrust() -> Self {
        Self {
            band_m: 0.35,
            sink_m_s: 1.5,
        }
    }
}

/// The answer of [`ballistic_landing`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Landing {
    /// The floor height the check used, meters (0 where the query has no floor).
    pub floor_y: f32,
    /// True when the body lands this step.
    pub landed: bool,
}

/// Whether a falling body at `pos` with vertical speed `vertical_vel` (m/s, +y up) lands.
///
/// The floor is [`FloorQuery::floor_with_rule`] at `pos` (0 where there is none). The body lands
/// when `pos.y <= floor + band_m` and `vertical_vel >= -sink_m_s`. The position is not moved: the
/// caller decides whether to snap to [`Landing::floor_y`]. One floor query.
pub fn ballistic_landing<Q: FloorQuery + ?Sized>(
    pos: [f32; 3],
    vertical_vel: f32,
    floor: &Q,
    rule: GroundRule,
    params: &LandingParams,
) -> Landing {
    let floor_y = ground_y(floor, pos, rule, 0.0);
    Landing {
        floor_y,
        landed: pos[1] <= floor_y + params.band_m && vertical_vel >= -params.sink_m_s,
    }
}

/// `vertical_vel` held to a sink no faster than `sink_m_s` (positive down): `-sink_m_s` when
/// `vertical_vel < -sink_m_s`, else `vertical_vel` unchanged.
#[inline]
#[must_use]
pub fn clamp_sink(vertical_vel: f32, sink_m_s: f32) -> f32 {
    if vertical_vel < -sink_m_s {
        -sink_m_s
    } else {
        vertical_vel
    }
}

/// A thrown arc: where it starts, how fast, and the floor at the throw.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ArcPlan {
    /// Release point, meters.
    pub origin: [f32; 3],
    /// Release velocity, m/s.
    pub vel: [f32; 3],
    /// Floor height at the thrower, meters: the impact height of a dropped (non-ballistic) arc.
    pub floor_y: f32,
    /// False for a drop at the feet: the impact is the origin on `floor_y` at once.
    pub ballistic: bool,
    /// True when the arc starts on the floor: the impact is the origin on `floor_y` at once.
    pub born_on_floor: bool,
}

/// The predicted end of an [`ArcPlan`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ArcImpact {
    /// Where the arc meets the floor (`y` on the floor), or where it is when the fuse runs out.
    pub point: [f32; 3],
    /// True when the fuse ran out in the air.
    pub airburst: bool,
    /// Steps flown, at least 1.
    pub ticks: u32,
}

/// The step limit of [`predict_arc_impact`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArcParams {
    /// Most steps a prediction flies, whatever the fuse.
    pub max_ticks: u32,
}

impl ArcParams {
    /// Fixture value: 600 steps. One partner game's number; not a default.
    #[must_use]
    pub const fn compat_fixture() -> Self {
        Self { max_ticks: 600 }
    }
}

/// [`predict_arc_impact`] over a floor callback: `floor(x, z)` is the ground height under the arc
/// after each step.
///
/// A non-ballistic or floor-born plan, or `dt <= 0`, gives the origin on `plan.floor_y` with one
/// tick. Otherwise the arc flies `clamp(ceil(fuse_s / dt), 1, max_ticks)` steps of
/// [`step_debris`] (gravity [`map_g`]`(gravity)`, air `air`), moving `pos += vel * dt` per axis;
/// the first step whose `pos.y <= floor(pos.x, pos.z)` ends it on the floor. Running out of steps
/// is an airburst.
#[allow(clippy::too_many_arguments)]
pub fn predict_arc_impact_over(
    plan: &ArcPlan,
    gravity: f32,
    air: f32,
    fuse_s: f32,
    dt: f32,
    params: &ArcParams,
    floor: impl Fn(f32, f32) -> f32,
) -> ArcImpact {
    predict_arc(plan, gravity, air, fuse_s, dt, params, |pos| {
        floor(pos[0], pos[2])
    })
}

/// The predicted end of a thrown arc over `floor` by `rule`.
///
/// [`predict_arc_impact_over`] with the floor read after each step by [`FloorQuery::floor_with_rule`]
/// at the arc's new position (its own height for [`GroundRule::Layered`]); where the query has no
/// floor, `plan.floor_y`. One floor query per step, at most `params.max_ticks` steps.
#[allow(clippy::too_many_arguments)]
pub fn predict_arc_impact<Q: FloorQuery + ?Sized>(
    plan: &ArcPlan,
    gravity: f32,
    air: f32,
    fuse_s: f32,
    dt: f32,
    params: &ArcParams,
    floor: &Q,
    rule: GroundRule,
) -> ArcImpact {
    predict_arc(plan, gravity, air, fuse_s, dt, params, |pos| {
        ground_y(floor, pos, rule, plan.floor_y)
    })
}

/// The integrator of [`predict_arc_impact_over`]; `floor(pos)` reads the ground at the arc's new
/// position after each step.
#[allow(clippy::too_many_arguments)]
fn predict_arc(
    plan: &ArcPlan,
    gravity: f32,
    air: f32,
    fuse_s: f32,
    dt: f32,
    params: &ArcParams,
    floor: impl Fn([f32; 3]) -> f32,
) -> ArcImpact {
    if plan.born_on_floor || !plan.ballistic || dt <= 0.0 {
        return ArcImpact {
            point: [plan.origin[0], plan.floor_y, plan.origin[2]],
            airburst: false,
            ticks: 1,
        };
    }
    let g = map_g(gravity);
    let mut pos = plan.origin;
    let mut vel = plan.vel;
    let steps = ((fuse_s / dt).ceil() as u32).clamp(1, params.max_ticks.max(1));
    for i in 0..steps {
        vel = step_debris(vel, g, air, dt);
        pos[0] += vel[0] * dt;
        pos[1] += vel[1] * dt;
        pos[2] += vel[2] * dt;
        let ground = floor(pos);
        if pos[1] <= ground {
            pos[1] = ground;
            return ArcImpact {
                point: pos,
                airburst: false,
                ticks: i + 1,
            };
        }
    }
    ArcImpact {
        point: pos,
        airburst: true,
        ticks: steps,
    }
}

/// A live arc body stepped by [`step_arc`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ArcBody {
    /// Position, meters.
    pub pos: [f32; 3],
    /// Velocity, m/s.
    pub vel: [f32; 3],
    /// Floor height under the body after the last step, meters.
    pub floor_y: f32,
    /// False for a dropped body: it never moves.
    pub ballistic: bool,
    /// True when it started on the floor: it never moves.
    pub born_on_floor: bool,
    /// Set when the body has met the floor.
    pub impacted: bool,
}

/// One step of a live arc over a floor callback, the same integrator as
/// [`predict_arc_impact_over`]. Returns true on the step it meets the floor.
///
/// A non-ballistic or floor-born body does not move (false). Otherwise: [`step_debris`], `pos +=
/// vel * dt`, `floor_y = floor(pos.x, pos.z)`; at or under it the body sits on it, stops and is
/// marked impacted.
pub fn step_arc_over(
    body: &mut ArcBody,
    dt: f32,
    gravity: f32,
    air: f32,
    floor: impl Fn(f32, f32) -> f32,
) -> bool {
    step_arc_with(body, dt, gravity, air, |pos, _| floor(pos[0], pos[2]))
}

/// One step of a live arc over `floor` by `rule`: [`step_arc_over`] with the floor read at the
/// body's new position (its own height for [`GroundRule::Layered`]); where the query has no
/// floor, the body's last `floor_y`. One floor query.
pub fn step_arc<Q: FloorQuery + ?Sized>(
    body: &mut ArcBody,
    dt: f32,
    gravity: f32,
    air: f32,
    floor: &Q,
    rule: GroundRule,
) -> bool {
    step_arc_with(body, dt, gravity, air, |pos, last| {
        ground_y(floor, pos, rule, last)
    })
}

/// The step of [`step_arc_over`]; `floor(pos, last_floor_y)` reads the ground at the new position.
fn step_arc_with(
    body: &mut ArcBody,
    dt: f32,
    gravity: f32,
    air: f32,
    floor: impl Fn([f32; 3], f32) -> f32,
) -> bool {
    if !body.ballistic || body.born_on_floor {
        return false;
    }
    let g = map_g(gravity);
    body.vel = step_debris(body.vel, g, air, dt);
    body.pos[0] += body.vel[0] * dt;
    body.pos[1] += body.vel[1] * dt;
    body.pos[2] += body.vel[2] * dt;
    body.floor_y = floor(body.pos, body.floor_y);
    if body.pos[1] <= body.floor_y {
        body.pos[1] = body.floor_y;
        body.vel = [0.0, 0.0, 0.0];
        body.impacted = true;
        return true;
    }
    false
}

/// Whether a falling shell at `pos` with velocity `vel` bursts on the ground: it is moving down
/// (`vel.y < 0`) and at or under the floor by `rule` (0 where the query has no floor). The game
/// decides which shells burst this way. One floor query.
pub fn ground_burst<Q: FloorQuery + ?Sized>(
    pos: [f32; 3],
    vel: [f32; 3],
    floor: &Q,
    rule: GroundRule,
) -> bool {
    vel[1] < 0.0 && pos[1] <= ground_y(floor, pos, rule, 0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::math;

    /// A throw from eye height, 18 m/s at 0.2 rad up along +z, over flat ground at 0.
    fn throw() -> ArcPlan {
        let (sp, cp) = (math::sin(0.2), math::cos(0.2));
        ArcPlan {
            origin: [0.0, 1.65, 0.0],
            vel: [0.0, 18.0 * sp, 18.0 * cp],
            floor_y: 0.0,
            ballistic: true,
            born_on_floor: false,
        }
    }

    #[test]
    fn predicted_impact_matches_the_stepped_arc() {
        let plan = throw();
        let dt = 1.0 / 60.0;
        let fuse = 3.0;
        let impact = predict_arc_impact_over(
            &plan,
            9.81,
            0.0,
            fuse,
            dt,
            &ArcParams::compat_fixture(),
            |_, _| 0.0,
        );
        assert!(!impact.airburst);
        let mut body = ArcBody {
            pos: plan.origin,
            vel: plan.vel,
            floor_y: 0.0,
            ballistic: true,
            born_on_floor: false,
            impacted: false,
        };
        let mut steps = 0u32;
        while !body.impacted && steps < 600 {
            step_arc_over(&mut body, dt, 9.81, 0.0, |_, _| 0.0);
            steps += 1;
        }
        assert!(body.impacted);
        assert_eq!(steps, impact.ticks);
        assert!((body.pos[0] - impact.point[0]).abs() < 1.0e-3);
        assert!((body.pos[2] - impact.point[2]).abs() < 1.0e-3);
        assert_eq!(body.pos[1], 0.0);
    }

    #[test]
    fn a_short_fuse_bursts_in_the_air_and_a_drop_lands_at_once() {
        let plan = throw();
        let impact = predict_arc_impact_over(
            &plan,
            9.81,
            0.0,
            0.1,
            1.0 / 60.0,
            &ArcParams::compat_fixture(),
            |_, _| 0.0,
        );
        assert!(impact.airburst);
        assert_eq!(impact.ticks, 6);
        assert!(impact.point[1] > 0.0);
        let drop = ArcPlan {
            ballistic: false,
            floor_y: 2.0,
            ..plan
        };
        let impact = predict_arc_impact_over(
            &drop,
            9.81,
            0.0,
            3.0,
            1.0 / 60.0,
            &ArcParams::compat_fixture(),
            |_, _| 0.0,
        );
        assert_eq!(
            impact,
            ArcImpact {
                point: [0.0, 2.0, 0.0],
                airburst: false,
                ticks: 1
            }
        );
    }

    #[test]
    fn clamp_sink_holds_a_fast_sink() {
        assert_eq!(clamp_sink(-3.5, 3.0), -3.0);
        assert_eq!(clamp_sink(-2.0, 3.0), -2.0);
        assert_eq!(clamp_sink(1.0, 3.0), 1.0);
    }
}
