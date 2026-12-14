// SPDX-License-Identifier: MPL-2.0
//! The default character step: an upright capsule on the swept collide-and-slide mover.

use crate::float::{det_clamp, det_max, det_min};
use crate::linalg::{Vec3, sqrt};
use crate::motion::{MoveReport, MoverBody, MoverContact, MoverShape, MoverWorld, SlideScratch, SweptSlide};
use crate::query::unified::HitSource;
use crate::query::world::QueryShape;

use super::{
    AirArgs, AirRule, CapsuleParams, CapsuleReport, CapsuleState, CharacterInput, CharacterStep,
    CharacterWorld, GroundState, PlatformLink, PlatformLoad, PlatformRule, StepRule,
};

/// Horizontal moves shorter than this, meters, never try a step up.
const STEP_MIN_MOVE: f32 = 1.0e-4;

/// A ground contact faces up when its normal's `y` is above this; flatter planes are walls.
const UP_FACING_Y: f32 = 1.0e-3;

/// The values a [`super::StepHook`] reads.
#[derive(Clone, Copy)]
pub struct StepArgs<'a> {
    /// The character's settings.
    pub params: &'a CapsuleParams,
    /// The swept-mover world.
    pub world: &'a dyn MoverWorld,
    /// The capsule center at the start of the move.
    pub start: Vec3,
    /// Where the move was headed.
    pub target: Vec3,
    /// Where the blocked move ended.
    pub blocked: Vec3,
}

impl core::fmt::Debug for StepArgs<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("StepArgs")
            .field("start", &self.start)
            .field("target", &self.target)
            .field("blocked", &self.blocked)
            .finish_non_exhaustive()
    }
}

/// What the ground test found.
#[derive(Clone, Copy, Debug)]
struct Ground {
    state: GroundState,
    normal: Vec3,
    point: Vec3,
    /// The owner when the mover world answered (not the floor query).
    body: Option<MoverBody>,
    layer: u32,
}

/// The default [`CharacterStep`]: an upright capsule ([`CapsuleParams::radius`],
/// [`CapsuleParams::half_height`]) moved by [`SweptSlide`] through a [`CharacterWorld`].
///
/// One tick, in this order (every product and sum is an `f32` operation in the order written):
///
/// 1. **Guards.** A `dt` that is not finite and positive changes nothing (`skipped`). A state with
///    a NaN or infinite word is reset to rest in the air, keeping a finite position (`recovered`).
///    NaN or infinite input components read as 0.
/// 2. **Ground at the start.** The capsule, lowered by [`CapsuleParams::ground_probe`], collects
///    the mover world's contacts; of those whose normal faces up (`y > 0.001`) the one with the
///    largest normal `y` is the ground (the first in the world's order on a tie). Without one, the
///    floor query's floor counts when the capsule's lowest point is at most `ground_probe` above it.
///    The ground is walkable when its normal `y >= walkable_normal_y`, steep otherwise. When this
///    finds no ground and the state's [`CapsuleState::platform`] was going down (`v.y < 0`), the
///    test is repeated with the capsule lowered by `ground_probe - v.y * dt`, and its result is the
///    ground when it is walkable and owned by that platform: the host moved the platform down by
///    that much since the last tick, further than `ground_probe` reaches at speed.
/// 3. **Platform.** Standing on walkable ground owned by a body with [`PlatformRule::Carry`], the
///    body's start-of-tick velocity `pv` is the platform velocity, and `mass * gravity` at the
///    contact point is reported as the body's load.
/// 4. **Velocity.** `v` is the stored own velocity plus the input impulse. On walkable ground its
///    horizontal part approaches the wish at `ground_accel * dt` (reaching it when closer) and a
///    downward `v.y` becomes 0; off it, the [`AirRule`] steers (a share of the ground acceleration,
///    or the game's hook), then a held jetpack thrusts (`v.y += accel * dt`, capped at `max_climb`
///    unless already faster; refused in a vacuum under [`super::AirlessThrust::Refuse`]), then
///    gravity adds `gravity * dt`.
/// 5. **Move.** [`SweptSlide::move_shape`] from the position toward `position + (v + pv) * dt`, with
///    velocity `v + pv` clipped against each plane relative to the plane owner's velocity.
/// 6. **Step up.** Walking, with [`StepRule::UpForwardDown`], when the horizontal progress fell
///    short of the horizontal move by more than 0.1 mm and, `ground_probe` further along the move, a
///    plane too steep to walk on faces against it (a ramp the move slid up is not a step): the
///    capsule moves up by `step_up`, then by the move's horizontal part, then is cast straight down
///    by the rise it gained plus `step_down`, stopping `skin` short of what it hits. When that end
///    has no walkable ground under it (as in 2: a short move leaves the capsule resting on the
///    rise's edge), the step is tried once more reaching `step_forward_retry` past where the move
///    was blocked, so that tick may carry the capsule up to `step_forward_retry` past the wished
///    move onto the tread. The step is taken when the end has walkable ground under it, its
///    end is at most `step_up` above the start and it got further horizontally than the blocked
///    move. [`StepRule::Hook`] asks the game instead.
/// 7. **Stick to the floor.** Walking at the start, with no upward impulse, when the move did not
///    end on walkable ground: the capsule is cast straight down by `step_down` (stopping `skin`
///    short) and keeps that end only when walkable ground is under it (as in 2). Otherwise the character has walked off a ledge and falls next tick.
/// 8. **Multi-level floor.** With a floor query: the floor under the capsule's lowest point (asked
///    from `step_up` above it) lifts the capsule onto it when the capsule ends below it; walking at
///    the start, a rise above `step_up` keeps the old horizontal position instead (a terrain wall),
///    and a floor within `step_down` below is snapped to.
/// 9. **Ground at the end** (as in 2), the layer, the air time, and the stored own velocity: the
///    mover's clipped velocity minus `pv` (with `y` at most 0 lost on a taken step), plus `pv` when
///    the character left walkable ground, minus the new platform's horizontal velocity when it
///    landed on one; on walkable ground `y` becomes 0 (a slope's rise is the mover's, each tick)
///    unless the character is lifting off (an upward impulse or thrust) and `y` is upward. A
///    non-finite result keeps the old position and stops the character.
///
/// `&mut self` holds the capsule shape and scratch buffers only; the step allocates nothing once
/// they have grown, provided the world does not allocate.
#[derive(Debug, Default)]
pub struct CapsuleStep {
    shape: Option<MoverShape>,
    scratch: SlideScratch,
    points: Vec<Vec3>,
    contacts: Vec<MoverContact>,
}

impl CapsuleStep {
    /// A step with empty scratch buffers.
    pub fn new() -> Self {
        Self::default()
    }

    fn ground(&mut self, params: &CapsuleParams, world: &CharacterWorld<'_>, pos: Vec3) -> Ground {
        self.ground_within(params, world, pos, params.ground_probe)
    }

    /// The ground test of [`CapsuleStep`] step 2 with the mover-world probe lowered by `probe`
    /// instead of `ground_probe` (the floor query still counts only within `ground_probe`).
    fn ground_within(
        &mut self,
        params: &CapsuleParams,
        world: &CharacterWorld<'_>,
        pos: Vec3,
        probe: f32,
    ) -> Ground {
        let foot = Vec3::new(pos.x, pos.y - params.foot_offset(), pos.z);
        let probe = Vec3::new(pos.x, pos.y - probe, pos.z);
        self.collect(params, world.mover, probe);
        let mut best: Option<&MoverContact> = None;
        for c in &self.contacts {
            if c.plane.normal.y > UP_FACING_Y && best.is_none_or(|b| c.plane.normal.y > b.plane.normal.y) {
                best = Some(c);
            }
        }
        let classify = |ny: f32| {
            if ny >= params.walkable_normal_y {
                GroundState::Walkable
            } else {
                GroundState::Steep
            }
        };
        let layer = world.floor.map_or(0, |f| f.layer_of_point([pos.x, pos.y, pos.z]));
        if let Some(c) = best {
            return Ground {
                state: classify(c.plane.normal.y),
                normal: c.plane.normal,
                point: c.plane.point,
                body: Some(c.body),
                layer,
            };
        }
        if let Some(floor) = world.floor
            && let Some(s) =
                floor.floor_with_rule([foot.x, foot.z], foot.y + params.step_up, world.ground_rule)
            && s.normal[1] > UP_FACING_Y
            && foot.y - s.y <= params.ground_probe
        {
            return Ground {
                state: classify(s.normal[1]),
                normal: Vec3::new(s.normal[0], s.normal[1], s.normal[2]),
                point: Vec3::new(foot.x, s.y, foot.z),
                body: None,
                layer,
            };
        }
        Ground {
            state: GroundState::Air,
            normal: Vec3::Y,
            point: foot,
            body: None,
            layer,
        }
    }

    /// Fill `self.contacts` with the mover world's planes against the capsule centered at `center`.
    fn collect(&mut self, params: &CapsuleParams, mover: &dyn MoverWorld, center: Vec3) {
        self.points.clear();
        self.points
            .push(Vec3::new(center.x, center.y - params.half_height, center.z));
        self.points
            .push(Vec3::new(center.x, center.y + params.half_height, center.z));
        self.contacts.clear();
        mover.collide(
            &QueryShape {
                points: &self.points,
                radius: params.radius,
            },
            &mut self.contacts,
        );
    }

    /// Whether a plane too steep to walk on (and not a ceiling) faces against the horizontal
    /// direction `(dx, dz)` within `ground_probe` of `center`: the wall a step up climbs.
    fn wall_ahead(
        &mut self,
        params: &CapsuleParams,
        mover: &dyn MoverWorld,
        center: Vec3,
        dx: f32,
        dz: f32,
    ) -> bool {
        let len = sqrt(dx * dx + dz * dz);
        if len <= 0.0 {
            return false;
        }
        let s = params.ground_probe / len;
        self.collect(
            params,
            mover,
            Vec3::new(center.x + dx * s, center.y, center.z + dz * s),
        );
        self.contacts.iter().any(|c| {
            let n = c.plane.normal;
            n.y < params.walkable_normal_y && n.y > -UP_FACING_Y && n.x * dx + n.z * dz < 0.0
        })
    }

    /// Cast the capsule centered at `from` straight down by at most `depth` and stop `skin` short of
    /// what it hits. The end is returned when walkable ground lies under it.
    ///
    /// A straight cast, not a slide: a slide down onto a stair edge follows the edge's rounded
    /// normal off the tread, and a slide down a ramp drifts sideways.
    fn drop_onto(
        &mut self,
        params: &CapsuleParams,
        world: &CharacterWorld<'_>,
        from: Vec3,
        depth: f32,
    ) -> Option<Vec3> {
        if depth.is_nan() || depth <= 0.0 {
            return None;
        }
        self.points.clear();
        self.points
            .push(Vec3::new(from.x, from.y - params.half_height, from.z));
        self.points
            .push(Vec3::new(from.x, from.y + params.half_height, from.z));
        let fraction = world.mover.cast(
            &QueryShape {
                points: &self.points,
                radius: params.radius,
            },
            Vec3::new(0.0, -depth, 0.0),
        );
        let fall = det_max(fraction * depth - params.slide.skin, 0.0);
        let end = Vec3::new(from.x, from.y - fall, from.z);
        (self.ground(params, world, end).state == GroundState::Walkable).then_some(end)
    }

    /// The up-forward-down step from `pos`: up by `step_up`, forward by `(dx, dz)`, then cast down by
    /// the rise plus `step_down` onto walkable ground.
    fn step_up_to(
        &mut self,
        params: &CapsuleParams,
        world: &CharacterWorld<'_>,
        pos: Vec3,
        dx: f32,
        dz: f32,
    ) -> Option<Vec3> {
        let (top, fwd) = self.with_slide(params, world.mover, |s| {
            let top = s
                .move_shape(pos, Vec3::ZERO, pos + Vec3::new(0.0, params.step_up, 0.0))
                .position;
            let fwd = s.move_shape(top, Vec3::ZERO, top + Vec3::new(dx, 0.0, dz));
            (top, fwd.position)
        });
        self.drop_onto(params, world, fwd, top.y - pos.y + params.step_down)
    }

    /// Run `f` with a swept mover over `world` built from the kept shape and scratch.
    fn with_slide<R>(
        &mut self,
        params: &CapsuleParams,
        world: &dyn MoverWorld,
        f: impl FnOnce(&mut SweptSlide<'_, dyn MoverWorld + '_>) -> R,
    ) -> R {
        let mut shape = self.shape.take().unwrap_or(MoverShape {
            points: Vec::new(),
            radius: params.radius,
        });
        shape.points.clear();
        shape.points.push(Vec3::new(0.0, -params.half_height, 0.0));
        shape.points.push(Vec3::new(0.0, params.half_height, 0.0));
        shape.radius = params.radius;
        let scratch = core::mem::take(&mut self.scratch);
        let mut slide = SweptSlide::with_scratch(params.slide, shape, world, scratch);
        let out = f(&mut slide);
        let (shape, scratch) = slide.into_parts();
        self.shape = Some(shape);
        self.scratch = scratch;
        out
    }
}

fn finite(v: Vec3) -> bool {
    v.x.is_finite() && v.y.is_finite() && v.z.is_finite()
}

fn finite_or_zero(v: Vec3) -> Vec3 {
    let f = |x: f32| if x.is_finite() { x } else { 0.0 };
    Vec3::new(f(v.x), f(v.y), f(v.z))
}

/// `from`'s horizontal part moved toward `to`'s by at most `max_change` (reaching it when closer).
fn approach_horizontal(from: Vec3, to: Vec3, max_change: f32) -> Vec3 {
    let dx = to.x - from.x;
    let dz = to.z - from.z;
    let len = sqrt(dx * dx + dz * dz);
    if len <= max_change {
        Vec3::new(to.x, from.y, to.z)
    } else if len > 0.0 {
        let s = max_change / len;
        Vec3::new(from.x + dx * s, from.y, from.z + dz * s)
    } else {
        from
    }
}

fn horizontal_len(v: Vec3) -> f32 {
    sqrt(v.x * v.x + v.z * v.z)
}

impl<'a> CharacterStep<CharacterWorld<'a>> for CapsuleStep {
    type Params = CapsuleParams;
    type State = CapsuleState;
    type Input = CharacterInput;
    type Report = CapsuleReport;

    fn step(
        &mut self,
        params: &CapsuleParams,
        world: &CharacterWorld<'a>,
        state: &mut CapsuleState,
        input: &CharacterInput,
        dt: f32,
    ) -> CapsuleReport {
        let _span = tracing::trace_span!("character_capsule_step").entered();
        let mut report = CapsuleReport::default();
        // 1. Guards.
        if !(dt.is_finite() && dt > 0.0) {
            report.skipped = true;
            return report;
        }
        if !state.is_finite() {
            let position = if finite(state.position) {
                state.position
            } else {
                Vec3::ZERO
            };
            *state = CapsuleState::at(position);
            report.recovered = true;
        }
        let wish = finite_or_zero(Vec3::new(input.wish.x, 0.0, input.wish.z));
        let impulse = finite_or_zero(input.impulse);
        let pos = state.position;

        // 2. Ground at the start.
        let mut g0 = self.ground(params, world, pos);
        if g0.state == GroundState::Air
            && let Some(link) = state.platform
            && link.velocity.y < 0.0
        {
            // The host moved the platform down by up to `-v.y * dt` since the last tick.
            let deeper = self.ground_within(params, world, pos, params.ground_probe - link.velocity.y * dt);
            if deeper.state == GroundState::Walkable
                && deeper
                    .body
                    .is_some_and(|b| b.source == HitSource::Body && b.stable_id == link.stable_id)
            {
                g0 = deeper;
            }
        }
        let walking = g0.state == GroundState::Walkable;
        report.was_walking = walking;

        // 3. Platform.
        let carry_body = match (params.platform, g0.body) {
            (PlatformRule::Carry, Some(body)) if walking && body.source == HitSource::Body => Some(body),
            _ => None,
        };
        let pv = carry_body.map_or(Vec3::ZERO, |b| b.velocity);
        report.platform_velocity = pv;
        report.platform_load = carry_body.map(|b| PlatformLoad {
            stable_id: b.stable_id,
            point: g0.point,
            force: params.mass * params.gravity,
        });

        // 4. Velocity.
        let mut v = state.velocity + impulse;
        if walking {
            v = approach_horizontal(v, wish, params.ground_accel * dt);
            if v.y < 0.0 {
                v.y = 0.0;
            }
        } else {
            v = match params.air {
                AirRule::Share(share) => approach_horizontal(v, wish, params.ground_accel * share * dt),
                AirRule::Hook(hook) => (hook.0)(&AirArgs {
                    velocity: v,
                    wish,
                    dt,
                    steep: g0.state == GroundState::Steep,
                    air_time: state.air_time,
                }),
            };
        }
        if input.thrust
            && let Some(jet) = params.jetpack
        {
            if world.airless && jet.airless == super::AirlessThrust::Refuse {
                report.thrust_refused = true;
            } else {
                let climbed = v.y + jet.accel * dt;
                v.y = if v.y > jet.max_climb {
                    v.y
                } else {
                    det_min(climbed, jet.max_climb)
                };
                report.thrusting = true;
            }
        }
        if !walking || report.thrusting {
            v += dt * params.gravity;
        }

        // 5. Move.
        let moving = v + pv;
        let target = pos + dt * moving;
        let mover = world.mover;
        let moved: MoveReport = self.with_slide(params, mover, |s| s.move_shape(pos, moving, target));
        let mut end = moved.position;
        let mut v_out = moved.velocity - pv;
        report.ceiling = moved.ceiling;

        // 6. Step up.
        let wanted = target - pos;
        let wanted_h = horizontal_len(wanted);
        let got_h = horizontal_len(end - pos);
        let lifting = impulse.y > 0.0 || report.thrusting;
        if walking
            && !lifting
            && wanted_h > STEP_MIN_MOVE
            && got_h + STEP_MIN_MOVE < wanted_h
            && self.wall_ahead(params, mover, end, wanted.x, wanted.z)
        {
            let stepped = match params.step_rule {
                StepRule::Off => None,
                StepRule::Hook(hook) => (hook.0)(&super::StepArgs {
                    params,
                    world: mover,
                    start: pos,
                    target,
                    blocked: end,
                }),
                StepRule::UpForwardDown => {
                    let (dx, dz) = (wanted.x / wanted_h, wanted.z / wanted_h);
                    let taken = |down: &Vec3| {
                        horizontal_len(*down - pos) > got_h + STEP_MIN_MOVE
                            && down.y - pos.y <= params.step_up
                    };
                    let reach = horizontal_len(end - pos) + params.step_forward_retry;
                    match self
                        .step_up_to(params, world, pos, dx * wanted_h, dz * wanted_h)
                        .filter(taken)
                    {
                        Some(p) => Some(p),
                        None if reach > wanted_h => self
                            .step_up_to(params, world, pos, dx * reach, dz * reach)
                            .filter(taken),
                        None => None,
                    }
                }
            };
            if let Some(p) = stepped
                && finite(p)
            {
                report.stepped_up = det_max(p.y - pos.y, 0.0);
                end = p;
                v_out = Vec3::new(v.x, det_min(v.y, 0.0), v.z);
            }
        }

        // 7. Stick to the floor.
        let ends_walking =
            moved.ground.is_some_and(|n| n.y >= params.walkable_normal_y) || report.stepped_up > 0.0;
        if walking
            && !lifting
            && !ends_walking
            && let Some(down) = self.drop_onto(params, world, end, params.step_down)
        {
            report.stuck_down = down.y < end.y;
            end = down;
        }

        // 8. Multi-level floor.
        if let Some(floor) = world.floor {
            let foot = end.y - params.foot_offset();
            if let Some(s) = floor.floor_with_rule([end.x, end.z], foot + params.step_up, world.ground_rule) {
                if s.y > foot {
                    let rise = s.y - (pos.y - params.foot_offset());
                    if walking && rise > params.step_up {
                        end = Vec3::new(pos.x, det_max(end.y, pos.y), pos.z);
                        v_out = Vec3::new(0.0, v_out.y, 0.0);
                    } else {
                        end.y = s.y + params.foot_offset();
                        if v_out.y < 0.0 {
                            v_out.y = 0.0;
                        }
                    }
                    report.floor_clamped = true;
                } else if walking && !lifting && !report.stuck_down && foot - s.y <= params.step_down {
                    let floor_walkable = s.normal[1] >= params.walkable_normal_y;
                    let stepped_off_mover = !ends_walking;
                    if floor_walkable && stepped_off_mover && foot - s.y > params.ground_probe {
                        end.y = s.y + params.foot_offset();
                        report.floor_clamped = true;
                    }
                }
            }
        }

        // 9. Ground at the end and the stored velocity.
        if !(finite(end) && finite(v_out)) {
            end = pos;
            v_out = Vec3::ZERO;
        }
        let g1 = self.ground(params, world, end);
        let walks = g1.state == GroundState::Walkable;
        if walking && !walks {
            report.left_ground = true;
            v_out += pv;
        }
        let new_platform = match (params.platform, g1.body) {
            (PlatformRule::Carry, Some(body)) if walks && body.source == HitSource::Body => Some(body),
            _ => None,
        };
        if !walking && walks {
            report.landed = true;
            report.landing_speed = det_max(-v.y, 0.0);
            if let Some(b) = new_platform {
                v_out.x -= b.velocity.x;
                v_out.z -= b.velocity.z;
            }
        }
        if walks && (v_out.y < 0.0 || !lifting) {
            v_out.y = 0.0;
        }
        state.position = end;
        state.velocity = v_out;
        state.ground = g1.state;
        state.ground_normal = g1.normal;
        state.ground_point = g1.point;
        state.platform = new_platform.map(|b| PlatformLink {
            stable_id: b.stable_id,
            velocity: b.velocity,
        });
        state.air_time = if walks {
            0.0
        } else {
            det_clamp(state.air_time + dt, 0.0, f32::MAX)
        };
        state.layer = g1.layer;
        report
    }
}
