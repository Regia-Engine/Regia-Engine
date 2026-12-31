// SPDX-License-Identifier: MPL-2.0
//! Vector-thrust hover law: one acceleration limit for the whole velocity error, lift along the
//! floor normal and a full 3D attitude.

use super::primitives::finite_velocity;
use super::{
    GroundHit, HoverClass, HoverClassRange, HoverError, HoverGround, HoverInput, HoverIntegrator,
    HoverOutcome, HoverRules, HoverSample, HoverSeamBody,
};
use crate::Mode;
use crate::float::{det_clamp, det_max, det_min};
use crate::hash::{Mix, StateHash};
use crate::linalg::{Quaternion, Vec3, sqrt};
use crate::state::{DetReader, DetState, DetStateError, DetWriter};

/// Largest accepted [`VectorHoverParams::substeps`].
const MAX_SUBSTEPS: u32 = 8;

/// Settings of the vector-thrust law ([`HoverRules::VectorThrustLaw`]).
///
/// The law reads [`HoverClass`] with these meanings where they differ from the axis-spring law:
/// `accel_drag_full` is the drag deceleration at `veloc_forward`; `alpha_steer` and `alpha_damp`
/// are the yaw angular accelerations with and without a yaw input; `alpha_track` is the pitch and
/// roll angular acceleration, all in rad/s²; `pitch_pitch` leans the nose up with the vertical aim.
/// `accel_drag_stop` stays unused.
///
/// A tick runs `substeps` equal parts of `h = 1 / (tick_hz * substeps)` seconds. Each part
/// evaluates all forces again, in this order, and every `f32` operation rounds before the next:
///
/// 1. **Floor.** `n0` is the floor normal under the origin and `n1` the one under
///    `position + v_xz * min(look_ahead_time, look_ahead_max / |v_xz|)`. The support normal is
///    `n = normalize(n0 + look_ahead_weight * n1)`. Clearance is `c = dot(position - floor, n)`.
/// 2. **Lift.** With `rest = altitude` and `x = c / rest`, the authority `a` is 1 up to
///    `authority_full`, 0 from `authority_zero` and linear between them. The lift acceleration along
///    `n` is `a * clamp(gravity * n.y + lift_spring * (1 - x) - lift_damper * closing, 0, lift_max)`,
///    where `closing` is the velocity along `n` relative to the rising floor. An unpowered body uses
///    `rest = altitude * idle_clearance`, `idle_spring` and `idle_damper`.
/// 3. **Predicted velocity.** `p = v + h * (gravity + lift + jump)`, then the drag factor
///    `p / (1 + h * k * |p|)` with `k = accel_drag_full / veloc_forward²`. A held jump accelerates by
///    `accel_jump` along the hull's up axis at any height.
/// 4. **Thrust.** The wanted velocity is `front * throttle * limit + right * strafe * veloc_strafe`
///    along the 3D hull axes, with `limit` the forward or reverse limit. The error `e` is the wanted
///    velocity minus `p`, without its part along `n`. Its share against the motion is
///    `b = max(0, -dot(e, t) / (|e| |t|))`, with `t` the part of `p` across `n`. The one limit for the
///    whole vector is `accel_thrust + (accel_brake - accel_thrust) * b`, times `coast_share` without
///    a drive input and times `air_share + (1 - air_share) * a`. The velocity changes by
///    `e * min(limit * h / |e|, 1)`.
/// 5. **Attitude.** The hull's up axis turns toward `n` (world up where `a` is 0), tilted by the class
///    leans. The wanted rate for a remaining angle measure `s` is
///    `min(attitude_gain * s, sqrt(2 * alpha_track * s), attitude_rate_max)`. Yaw turns toward
///    `turn * omega_at(speed)`. The rates change by at most their angular acceleration times `h`.
/// 6. **Motion.** Position and rotation advance with the new velocity and rates; world bounds, the
///    ceiling and the floor at `contact_clearance * altitude` then stop the body.
///
/// The law does not read `HoverInput::turbo`, `manual` or `player`, and it moves the origin only: a
/// host adds hull contacts through the solver seam.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VectorHoverParams {
    /// Floating-point environment and execution mode.
    pub mode: Mode,
    /// Equal parts of a tick, `1..=8`; the forces are evaluated again in each.
    pub substeps: u32,
    /// Accepted range of the class numbers.
    pub class_range: HoverClassRange,
    /// Fixed tick frequency, hertz.
    pub tick_hz: f32,
    /// Downward acceleration, metres per second squared.
    pub gravity: f32,
    /// Lift for a clearance error of one rest height, metres per second squared.
    pub lift_spring: f32,
    /// Lift against motion along the floor normal, per second.
    pub lift_damper: f32,
    /// Largest lift acceleration, metres per second squared.
    pub lift_max: f32,
    /// Clearance ratio up to which lift, thrust and attitude have full authority.
    pub authority_full: f32,
    /// Clearance ratio from which the floor has no authority; above `authority_full`.
    pub authority_zero: f32,
    /// Rest clearance of an unpowered body as a share of the class altitude, above zero.
    pub idle_clearance: f32,
    /// `lift_spring` of an unpowered body.
    pub idle_spring: f32,
    /// `lift_damper` of an unpowered body.
    pub idle_damper: f32,
    /// Look-ahead distance per unit of horizontal speed, seconds.
    pub look_ahead_time: f32,
    /// Largest look-ahead distance, metres.
    pub look_ahead_max: f32,
    /// Weight of the look-ahead normal against the normal under the body.
    pub look_ahead_weight: f32,
    /// Share of the acceleration limit used without a drive input.
    pub coast_share: f32,
    /// Share of the acceleration limit left where the floor has no authority.
    pub air_share: f32,
    /// Wanted pitch and roll rate per unit of attitude error, per second.
    pub attitude_gain: f32,
    /// Largest wanted pitch and roll rate, radians per second.
    pub attitude_rate_max: f32,
    /// Lowest clearance of the origin as a share of the class altitude.
    pub contact_clearance: f32,
}

impl Default for VectorHoverParams {
    fn default() -> Self {
        Self {
            mode: Mode::Strict,
            substeps: 2,
            class_range: HoverClassRange::NonNegative,
            tick_hz: 60.0,
            gravity: 10.0,
            lift_spring: 16.0,
            lift_damper: 8.0,
            lift_max: 40.0,
            authority_full: 1.0,
            authority_zero: 2.0,
            idle_clearance: 0.5,
            idle_spring: 8.0,
            idle_damper: 8.0,
            look_ahead_time: 0.25,
            look_ahead_max: 4.0,
            look_ahead_weight: 1.0,
            coast_share: 0.5,
            air_share: 0.25,
            attitude_gain: 4.0,
            attitude_rate_max: 2.0,
            contact_clearance: 0.25,
        }
    }
}

impl VectorHoverParams {
    fn to_array(self) -> [f32; 18] {
        [
            self.tick_hz,
            self.gravity,
            self.lift_spring,
            self.lift_damper,
            self.lift_max,
            self.authority_full,
            self.authority_zero,
            self.idle_clearance,
            self.idle_spring,
            self.idle_damper,
            self.look_ahead_time,
            self.look_ahead_max,
            self.look_ahead_weight,
            self.coast_share,
            self.air_share,
            self.attitude_gain,
            self.attitude_rate_max,
            self.contact_clearance,
        ]
    }

    /// Bit 0 is Fast mode, bit 1 the any-finite class range.
    fn flags(self) -> u8 {
        u8::from(self.mode == Mode::Fast) | (u8::from(self.class_range == HoverClassRange::AnyFinite) << 1)
    }

    /// Whether every number is finite and not negative, the divisors are positive and `substeps`
    /// is in range. An invalid value makes the step return [`HoverError::BadParams`].
    pub fn is_valid(&self) -> bool {
        self.to_array().iter().all(|v| v.is_finite() && *v >= 0.0)
            && (1..=MAX_SUBSTEPS).contains(&self.substeps)
            && self.tick_hz > 0.0
            && self.idle_clearance > 0.0
            && self.authority_zero > self.authority_full
    }
}

/// Saved state of the vector-thrust law, including its world pose.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VectorHoverState {
    /// World position of the origin, metres.
    pub position: Vec3,
    /// World rotation, unit length. The hull axes are +X right, +Y up and +Z front.
    pub rotation: Quaternion,
    /// World velocity, metres per second.
    pub velocity: Vec3,
    /// Rates about the hull's right, up and front axes, radians per second.
    pub rates: Vec3,
    /// Per-body movement settings; [`VectorHoverParams`] lists how this law reads them.
    pub class: HoverClass,
    /// Whether the engine runs. Without it the idle support applies and all input is ignored.
    pub powered: bool,
}

impl VectorHoverState {
    /// Neutral class numbers for this law: [`HoverClass::default`] with an attitude acceleration.
    pub fn neutral_class() -> HoverClass {
        HoverClass {
            alpha_track: 8.0,
            ..HoverClass::default()
        }
    }

    /// An unrotated powered body at rest at `position`.
    pub fn new(class: HoverClass, position: Vec3) -> Self {
        Self {
            position,
            rotation: Quaternion::IDENTITY,
            velocity: Vec3::ZERO,
            rates: Vec3::ZERO,
            class,
            powered: true,
        }
    }
}

impl Default for VectorHoverState {
    fn default() -> Self {
        Self::new(Self::neutral_class(), Vec3::ZERO)
    }
}

/// Floor data of one part of a tick.
struct Support {
    height: f32,
    under: Vec3,
    normal: Vec3,
    rise: f32,
    ceiling: Option<f32>,
}

fn normal_of(s: &HoverSample) -> Vec3 {
    Vec3::new(-s.gradient[0], 1.0, -s.gradient[1]).normalize()
}

fn support<G: HoverGround + ?Sized>(g: &G, pos: Vec3, v: Vec3, p: &VectorHoverParams) -> Option<Support> {
    let here = g.hover_sample(pos)?;
    let under = normal_of(&here);
    let mut normal = under;
    let speed = sqrt(v.x * v.x + v.z * v.z);
    if speed > 0.0 && p.look_ahead_weight > 0.0 {
        let time = det_min(p.look_ahead_time, p.look_ahead_max / speed);
        let ahead = Vec3::new(pos.x + v.x * time, pos.y, pos.z + v.z * time);
        if let Some(next) = g.hover_sample(ahead) {
            normal = (under + normal_of(&next).scale(p.look_ahead_weight)).normalize();
        }
    }
    Some(Support {
        height: here.height,
        under,
        normal,
        rise: here.rise,
        ceiling: here.ceiling,
    })
}

/// Move `value` toward `target` by at most `step`.
fn approach(value: f32, target: f32, step: f32) -> f32 {
    value + det_clamp(target - value, -step, step)
}

/// Sanitized commands of one tick.
struct Drive {
    throttle: f32,
    strafe: f32,
    turn: f32,
    aim: f32,
    jump: bool,
    yaw_command: Option<f32>,
}

fn part<G: HoverGround + ?Sized>(
    s: &mut VectorHoverState,
    d: &Drive,
    g: &G,
    p: &VectorHoverParams,
    h: f32,
    hit: &mut GroundHit,
) {
    let c = s.class;
    let axes = s.rotation.to_matrix();
    let (right, up, front) = (axes.cx, axes.cy, axes.cz);
    let floor = support(g, s.position, s.velocity, p);

    let mut authority = 0.0;
    let mut normal = Vec3::Y;
    let mut accel = Vec3::new(0.0, -p.gravity, 0.0);
    if let Some(f) = &floor {
        normal = f.normal;
        let (rest, spring, damper) = if s.powered {
            (c.altitude, p.lift_spring, p.lift_damper)
        } else {
            (c.altitude * p.idle_clearance, p.idle_spring, p.idle_damper)
        };
        let clearance = (s.position.y - f.height) * normal.y;
        let ratio = clearance / rest;
        authority = det_clamp(
            (p.authority_zero - ratio) / (p.authority_zero - p.authority_full),
            0.0,
            1.0,
        );
        let along = s.velocity.dot(normal) - f.rise * normal.y;
        let lift = p.gravity * normal.y + spring * (1.0 - ratio) - damper * along;
        accel += normal.scale(authority * det_clamp(lift, 0.0, p.lift_max));
    }
    if d.jump {
        accel += up.scale(c.accel_jump);
    }

    let mut v = s.velocity + accel.scale(h);
    if c.veloc_forward != 0.0 {
        let k = det_max(c.accel_drag_full, 0.0) / (c.veloc_forward * c.veloc_forward);
        v = v.scale(1.0 / (1.0 + h * k * v.length()));
    }

    if s.powered {
        let limit = if d.throttle >= 0.0 {
            c.veloc_forward
        } else {
            c.veloc_reverse
        };
        let wanted = front.scale(d.throttle * limit) + right.scale(d.strafe * c.veloc_strafe);
        let error = wanted - v;
        let error = error - normal.scale(error.dot(normal));
        let across = v - normal.scale(v.dot(normal));
        let (size, dir) = error.length_and_normalize();
        if size > 0.0 {
            let against = det_max(-dir.dot(across.normalize()), 0.0);
            let mut cap = c.accel_thrust + (c.accel_brake - c.accel_thrust) * against;
            if d.throttle == 0.0 && d.strafe == 0.0 {
                cap *= p.coast_share;
            }
            cap *= p.air_share + (1.0 - p.air_share) * authority;
            v += dir.scale(det_min(cap * h, size));
        }
    }

    let speed = sqrt(v.x * v.x + v.z * v.z);
    let lean = c.pitch_thrust * d.throttle - c.pitch_pitch * d.aim;
    let side = c.roll_strafe * d.strafe + c.roll_steer * d.turn;
    let base = Vec3::Y.scale(1.0 - authority) + normal.scale(authority);
    let target = (base + front.scale(lean) + right.scale(side)).normalize();
    let mut turn = up.cross(target);
    if up.dot(target) < 0.0 {
        // Past a right angle the cross product shrinks again; keep the full turn.
        turn = turn.normalize();
        if turn == Vec3::ZERO {
            turn = right;
        }
    }
    let (size, dir) = turn.length_and_normalize();
    let track = det_max(c.alpha_track, 0.0);
    let rate = det_min(
        det_min(p.attitude_gain * size, sqrt(2.0 * track * size)),
        p.attitude_rate_max,
    );
    let yaw = d.yaw_command.unwrap_or(d.turn * c.omega_at(speed));
    let yaw_accel = if d.turn == 0.0 && d.yaw_command.is_none() {
        c.alpha_damp
    } else {
        c.alpha_steer
    };
    s.rates = Vec3::new(
        approach(s.rates.x, rate * dir.dot(right), track * h),
        approach(s.rates.y, yaw, det_max(yaw_accel, 0.0) * h),
        approach(s.rates.z, rate * dir.dot(front), track * h),
    );
    let spin = right.scale(s.rates.x) + up.scale(s.rates.y) + front.scale(s.rates.z);
    s.rotation = s.rotation.integrate(spin.scale(h));

    let mut pos = s.position + v.scale(h);
    if let Some([min_x, max_x, min_z, max_z]) = g.hover_bounds() {
        for (x, speed, lo, hi) in [
            (&mut pos.x, &mut v.x, min_x, max_x),
            (&mut pos.z, &mut v.z, min_z, max_z),
        ] {
            if *x < lo || *x > hi {
                *x = det_clamp(*x, lo, hi);
                *speed = 0.0;
            }
        }
    }
    if let Some(limit) = floor.as_ref().and_then(|f| f.ceiling)
        && pos.y > limit
    {
        pos.y = limit;
        v.y = det_min(v.y, 0.0);
    }
    let lowest = c.altitude * p.contact_clearance;
    let landed = g.hover_sample(pos).map(|f| (f.height, normal_of(&f), f.rise));
    let landed = landed.or(floor
        .map(|f| (f.height, f.under, f.rise))
        .filter(|f| pos.y >= f.0));
    if let Some((height, under, rise)) = landed
        && pos.y < height + lowest
    {
        pos.y = height + lowest;
        let closing = rise * under.y - v.dot(under);
        if closing > 0.0 {
            v += under.scale(closing);
            hit.terrain = det_max(hit.terrain, closing);
        }
    }
    s.position = pos;
    s.velocity = v;
}

impl HoverIntegrator for VectorHoverState {
    type Input = HoverInput;
    type Params = VectorHoverParams;
    type Report = HoverOutcome;
    const LAW: HoverRules = HoverRules::VectorThrustLaw;
    fn mode(p: &VectorHoverParams) -> Mode {
        p.mode
    }
    /// A non-finite start position is refused without writing state. Other non-finite motion is
    /// replaced with zero or no rotation, and a tick that computes a non-finite pose keeps the old
    /// pose and stops the body. [`HoverOutcome::non_finite`] reports each case.
    fn integrate<G: HoverGround + ?Sized>(
        &mut self,
        input: &HoverInput,
        g: &G,
        p: &VectorHoverParams,
    ) -> Result<HoverOutcome, HoverError> {
        if !p.is_valid() || !self.class.valid(p.class_range) {
            return Err(HoverError::BadParams);
        }
        let mut out = HoverOutcome::default();
        if !self.position.is_finite() {
            out.non_finite = true;
            return Ok(out);
        }
        out.surface = g.hover_surface(self.position);
        let mut s = *self;
        let turned = s.rotation.v.is_finite() && s.rotation.s.is_finite();
        if !turned {
            s.rotation = Quaternion::IDENTITY;
        }
        let (velocity, bad_velocity) = finite_velocity(s.velocity);
        let (rates, bad_rates) = finite_velocity(s.rates);
        (s.velocity, s.rates) = (velocity, rates);
        out.non_finite = !turned || bad_velocity || bad_rates;
        let held = (s.position, s.rotation);

        let pilot = input.pilot();
        let live = s.powered && !input.frozen;
        let axis = |v: f32| if live { v } else { 0.0 };
        let drive = Drive {
            throttle: axis(pilot.throttle),
            strafe: axis(pilot.strafe),
            turn: axis(pilot.turn),
            aim: axis(pilot.aim),
            jump: live && pilot.jump,
            yaw_command: input.yaw_command.filter(|v| live && v.is_finite()),
        };
        let h = 1.0 / (p.tick_hz * p.substeps as f32);
        for _ in 0..p.substeps {
            part(&mut s, &drive, g, p, h, &mut out.hit);
        }

        let finite = s.position.is_finite()
            && s.velocity.is_finite()
            && s.rates.is_finite()
            && s.rotation.v.is_finite()
            && s.rotation.s.is_finite();
        if !finite {
            out.non_finite = true;
            (s.position, s.rotation) = held;
            (s.velocity, s.rates) = (Vec3::ZERO, Vec3::ZERO);
        }
        *self = s;
        Ok(out)
    }
}

impl HoverSeamBody for VectorHoverState {
    fn seam_position(&self) -> Vec3 {
        self.position
    }
    fn seam_rotation(&self) -> Quaternion {
        self.rotation
    }
    fn seam_velocity(&self) -> Vec3 {
        self.velocity
    }
    fn set_seam_position(&mut self, position: Vec3) {
        self.position = position;
    }
    fn set_seam_velocity(&mut self, velocity: Vec3) {
        self.velocity = velocity;
    }
}

impl StateHash for VectorHoverState {
    fn hash_into(&self, m: &mut Mix) {
        self.position.hash_into(m);
        self.rotation.hash_into(m);
        self.velocity.hash_into(m);
        self.rates.hash_into(m);
        self.class.hash_into(m);
        self.powered.hash_into(m);
    }
}
impl DetState for VectorHoverState {
    const STATE_TAG: [u8; 8] = *b"hovervec";
    const STATE_VERSION: u32 = 1;
    fn save(&self, w: &mut DetWriter) {
        self.position.save(w);
        self.rotation.save(w);
        self.velocity.save(w);
        self.rates.save(w);
        self.class.save(w);
        w.bool(self.powered);
    }
    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            position: Vec3::load(r)?,
            rotation: Quaternion::load(r)?,
            velocity: Vec3::load(r)?,
            rates: Vec3::load(r)?,
            class: HoverClass::load(r)?,
            powered: r.bool()?,
        })
    }
}

impl StateHash for VectorHoverParams {
    fn hash_into(&self, m: &mut Mix) {
        self.flags().hash_into(m);
        self.substeps.hash_into(m);
        self.to_array().hash_into(m);
    }
}
impl DetState for VectorHoverParams {
    const STATE_TAG: [u8; 8] = *b"hvvecprm";
    const STATE_VERSION: u32 = 1;
    fn save(&self, w: &mut DetWriter) {
        w.u8(self.flags());
        w.u32(self.substeps);
        for v in self.to_array() {
            w.f32(v);
        }
    }
    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let flags = r.u8()?;
        if flags > 3 {
            return Err(DetStateError::bad_value("vector hover mode"));
        }
        let substeps = r.u32()?;
        let mut a = [0.0; 18];
        for v in &mut a {
            *v = r.f32()?;
        }
        Ok(Self {
            mode: if flags & 1 == 0 { Mode::Strict } else { Mode::Fast },
            substeps,
            class_range: if flags & 2 == 0 {
                HoverClassRange::NonNegative
            } else {
                HoverClassRange::AnyFinite
            },
            tick_hz: a[0],
            gravity: a[1],
            lift_spring: a[2],
            lift_damper: a[3],
            lift_max: a[4],
            authority_full: a[5],
            authority_zero: a[6],
            idle_clearance: a[7],
            idle_spring: a[8],
            idle_damper: a[9],
            look_ahead_time: a[10],
            look_ahead_max: a[11],
            look_ahead_weight: a[12],
            coast_share: a[13],
            air_share: a[14],
            attitude_gain: a[15],
            attitude_rate_max: a[16],
            contact_clearance: a[17],
        })
    }
}
