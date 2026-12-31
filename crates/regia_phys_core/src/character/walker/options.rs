// SPDX-License-Identifier: MPL-2.0
//! Opt-in movement rules of the character family.
//!
//! [`WalkerOptions`] is the `options` field of [`super::WalkerParams`]. Its default selects the
//! operation order of the parent module, bit for bit. Each field changes one part of the tick, and
//! the fields combine freely.
//!
//! # Exact operation order with options
//!
//! Notation: `dt` is the tick, `h1 = dt*split_fraction`, `h2 = dt*(1-split_fraction)`, `n` the unit
//! floor normal under the start position (up when there is none), `v0` and `p0` the start velocity and
//! position, `k` the condition factor, `dot(a,b) = (a.x*b.x + a.y*b.y) + a.z*b.z`,
//! `unit(a) = a*(1/sqrt(dot(a,a)))`. All arithmetic is f32 with one rounding per operation.
//!
//! 1. **State check.** [`NonFiniteVelocityRule`] refuses a non-finite velocity or replaces the whole
//!    vector by zero.
//! 2. **Phase.** A supported character is on the ground. Without support it is rising when
//!    `v0.y >= 0`, falling otherwise. `ground`, `rising` and `falling` each select the
//!    [`ControlParams`] of their phase; `None` uses the parent settings (`max_speed` on every axis,
//!    `acceleration`, `braking`, and `air_control` without support). Every field of the selected set
//!    except the three lean gains is multiplied by `k` once.
//! 3. **Body axes.** With [`RotationRule::Attitude`], `f = unit(front)`, `r = unit(cross(up, f))`,
//!    `u = cross(f, r)` from the stored axes. Otherwise `f = (sin yaw, 0, cos yaw)`,
//!    `r = (cos yaw, 0, -sin yaw)` and `u = +Y`.
//! 4. **Command.** [`CommandFrame::World`] keeps the parent equation. [`CommandFrame::Body`] reads
//!    `movement` as `[lateral, forward] = [q, t]` and gives `w = r*(q*lateral) + f*(t*s)`, where `s` is
//!    the forward speed for `t >= 0` and the reverse speed otherwise. Posture, size and slope factors
//!    multiply each speed first. On the ground [`SlopeCommand::Project`] then subtracts `n*dot(w, n)`
//!    and does not restore the length.
//! 5. **Control.** [`AccelerationRule::VelocityChange`] limits the horizontal change as the parent
//!    module does. [`AccelerationRule::InverseStep`] forms `a = (w - v0)*(1/dt)` in three dimensions
//!    (Y is zero without support) and, for [`super::VelocityRule::Radial`], replaces it by
//!    `a*(cap/length(a))` when it is longer than `cap`; `PerAxis` clamps each component to `cap` and
//!    `Desired` has no cap. A zero cap gives zero.
//! 6. **Total acceleration.** With [`ControlKick::BeforeDrift`] the control change is added to the
//!    velocity in full before integration. With [`ControlKick::Split`] it joins the total as an
//!    acceleration. Then, in this order: gravity `(0, -gravity, 0)` without support, or always with
//!    [`GravityRule::Always`]; the falling drag `d` of [`FallDragRule`]; and for
//!    [`JumpRule::Impulse`] on a jump tick `unit(n*normal_weight + Y*up_weight)*(jump/dt)`.
//! 7. **Integration** with the parent's [`super::IntegrationRule`]. For `KickDriftKick` with
//!    [`GravityRule::Always`] or [`ContactRule::Normal`] the order is: first kick over `h1`, drift,
//!    obstacle hook, boundary, floor contact, second kick over `h2`, roof. A blocked step takes no
//!    second kick. Every other combination completes the integration before the obstacle hook.
//! 8. **Contact.** [`ContactRule::Level`] is the parent's rule. [`ContactRule::Normal`] sets
//!    `p.y = floor.y` when `p.y <= floor.y`, removes `n1*dot(v, n1)` when that product is negative
//!    (`n1` is the normal at the destination), and leaves the character supported when the remaining
//!    `dot(v, n1) < rest_speed` on a walkable floor and the tick launched no jump.
//! 9. **Rotation.** See [`RotationRule::Attitude`].

use super::{WalkerError, finite, nonnegative};
use crate::DetMath;
use crate::float::det_clamp;
use crate::hash::{Mix, StateHash};
use crate::linalg::Vec3;
use crate::state::{DetReader, DetStateError, DetWriter};

/// When gravity acts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GravityRule {
    /// Only without support.
    #[default]
    Unsupported,
    /// On every tick. The floor contact removes it, and a later half-kick still applies its share, so
    /// a resting character ends a tick with `vy = -gravity*h2`.
    Always,
}

/// The axes of [`super::WalkerInput::movement`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandFrame {
    /// World X and Z; the speed is the phase's forward speed in every direction.
    #[default]
    World,
    /// `[lateral, forward]` along the body axes, each with its own speed.
    Body,
}

/// How the commanded velocity follows a sloped floor.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlopeCommand {
    /// The command stays horizontal.
    #[default]
    Horizontal,
    /// Remove the component along the floor normal, without restoring the length.
    Project,
}

/// How the control acceleration is formed and limited.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccelerationRule {
    /// Limit the horizontal velocity change to `acceleration*dt`.
    #[default]
    VelocityChange,
    /// Multiply the three-dimensional velocity error by `1/dt` and limit that to `acceleration`.
    InverseStep,
}

/// Where the control change enters the integration.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlKick {
    /// In full before the integration.
    #[default]
    BeforeDrift,
    /// As an acceleration, spread over the kicks of the integration rule.
    Split,
}

/// What a jump command does to a supported character.
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum JumpRule {
    /// Replace the vertical velocity by the jump speed.
    #[default]
    SetVertical,
    /// Add the jump speed along `unit(n*normal_weight + Y*up_weight)`, as an acceleration over the
    /// kicks of the integration rule.
    Impulse {
        /// Weight of the floor normal, nonnegative.
        normal_weight: f32,
        /// Weight of the up axis, nonnegative; the two weights cannot both be zero.
        up_weight: f32,
    },
}

/// Quadratic drag while falling (no support and `v0.y < 0`). Coefficients are in 1/m.
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum FallDragRule {
    /// No drag.
    #[default]
    None,
    /// `+Y * ((coefficient*v0.y)*v0.y)`.
    Vertical {
        /// Drag coefficient, nonnegative.
        coefficient: f32,
    },
    /// `u * ((coefficient*length(v0)) * max(-dot(v0, u), 0))` along the body's up axis `u`.
    BodyUp {
        /// Drag coefficient, nonnegative.
        coefficient: f32,
    },
}

/// How a floor contact changes the velocity and when it supports the character.
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ContactRule {
    /// Follow or land on the floor as the parent module describes and set `vy = 0`.
    #[default]
    Level,
    /// Contact only where the character is at or below the floor; remove only the velocity into the
    /// normal. A zero `snap_down` then means that a supported character never follows a falling floor,
    /// and a followed floor removes the velocity along the normal in both directions.
    Normal {
        /// The character rests when its remaining speed along the normal is below this value, in
        /// meters per second, nonnegative. Zero rests only on a remaining inward speed.
        rest_speed: f32,
    },
}

/// Terrain limits that can be switched off; the default keeps all three.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TerrainLimits {
    /// Every floor is walkable; `min_floor_normal_y` is not read.
    pub any_slope: bool,
    /// A supported character climbs any rise of the floor nearest its height, and an unsupported one
    /// may land on a floor above its start height. `step_up` then only raises the height from which an
    /// unsupported character looks for a floor.
    pub any_step: bool,
    /// A supported character follows its floor down any distance; `snap_down` is not read.
    pub any_snap: bool,
}

/// Which [`super::WalkerInput::condition`] values a tick accepts.
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ConditionRule {
    /// Any finite nonnegative factor; anything else is `character_bad_input`.
    #[default]
    Refuse,
    /// Clamp to `[0, 1]`. A factor inside the interval is used bit for bit, a negative zero included.
    Clamp {
        /// The factor used for an infinite or NaN input, in `[0, 1]`.
        non_finite: f32,
    },
}

/// What a tick does with a non-finite start velocity.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NonFiniteVelocityRule {
    /// Return `character_bad_state`.
    #[default]
    Refuse,
    /// Continue with a zero velocity vector.
    Zero,
}

/// What the tick keeps about the character's facing.
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum RotationRule {
    /// A yaw angle advanced by [`super::WalkerInput::yaw_rate`].
    #[default]
    YawAngle,
    /// A full orientation with yaw, pitch and roll rates, kept in [`super::WalkerState::attitude`].
    /// `yaw_rate` is not read; [`super::WalkerInput::turn`] and [`super::WalkerInput::aim`] steer.
    ///
    /// With the phase's gains (step 2 of the module docs), `q`, `t` the movement command after the
    /// input limit, `c(x) = clamp(x, -max_rate, max_rate)`:
    /// ```text
    /// limit = idle_rate + (moving_rate - idle_rate)*min(t*t + q*q, 1)
    /// yaw'   = c(yaw + (clamp(turn - yaw/limit, -1, 1)*gain)*dt)
    /// ref    = unit(n + Y*tilt_up_weight) on the ground, +Y otherwise
    /// pitch' = c(pitch + (((-dot(ref,f) - t*pitch_forward) + aim*pitch_aim)*tracking - pitch*damping)*dt)
    /// roll'  = c(roll + ((q*roll_lateral + dot(ref,r))*tracking - roll*damping)*dt)
    /// ```
    /// A zero `limit` brakes the yaw rate at full gain and ignores `turn`. When tracking and damping are
    /// both zero, the pitch and roll rates are left alone. The axes then turn by the angle `rate'*dt`,
    /// yaw first, then pitch, then roll, with `(s, c)` the sine and cosine of each angle:
    /// ```text
    /// yaw:   f, r = f*c + r*s, r*c - f*s
    /// pitch: f, u = f*c + u*s, u*c - f*s
    /// roll:  r, u = r*c - u*s, u*c + r*s
    /// ```
    /// and are made orthonormal again as in step 3. Sine and cosine use
    /// [`DetMath::sin_cos_taylor_small`] up to 0.5 radians and [`DetMath::sin_cos`] above.
    /// [`super::WalkerState::yaw`] becomes `atan2(f.x, f.z)` under the parent's yaw rule.
    Attitude {
        /// Largest magnitude of each angular rate in radians per second, nonnegative.
        max_rate: f32,
        /// Weight of the up axis against the floor normal in the ground reference, nonnegative.
        tilt_up_weight: f32,
    },
}

/// Yaw steering gains of one phase.
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TurnParams {
    /// Yaw acceleration at a full steering error, in rad/s^2.
    pub gain: f32,
    /// Yaw-rate limit without a movement command, in rad/s.
    pub idle_rate: f32,
    /// Yaw-rate limit at a full movement command, in rad/s.
    pub moving_rate: f32,
}

/// Pitch and roll tracking gains of one phase.
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TiltParams {
    /// Damping of the pitch and roll rates, in 1/s.
    pub damping: f32,
    /// Acceleration per unit of tilt error, in rad/s^2.
    pub tracking: f32,
    /// Tilt error per unit of [`super::WalkerInput::aim`]; not scaled by the condition factor.
    pub pitch_aim: f32,
    /// Forward lean per unit of forward command; not scaled by the condition factor.
    pub pitch_forward: f32,
    /// Sideways lean per unit of lateral command; not scaled by the condition factor.
    pub roll_lateral: f32,
}

/// Movement settings of one phase (ground, rising or falling); they replace the parent's
/// `max_speed`, `acceleration`, `braking` and `air_control` in that phase.
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ControlParams {
    /// Speed along the body front axis, or in every direction for [`CommandFrame::World`].
    pub forward_speed: f32,
    /// Speed against the body front axis.
    pub reverse_speed: f32,
    /// Speed along the body right axis, in both directions.
    pub lateral_speed: f32,
    /// Acceleration limit with a movement command.
    pub acceleration: f32,
    /// Acceleration limit without a movement command.
    pub braking: f32,
    /// Yaw steering, read by [`RotationRule::Attitude`].
    pub turn: TurnParams,
    /// Pitch and roll tracking, read by [`RotationRule::Attitude`].
    pub tilt: TiltParams,
}
impl ControlParams {
    /// Every speed, acceleration, steering, damping and tracking value times `k`, once each; the
    /// three lean gains are unchanged.
    #[must_use]
    pub fn scaled(self, k: f32) -> Self {
        Self {
            forward_speed: self.forward_speed * k,
            reverse_speed: self.reverse_speed * k,
            lateral_speed: self.lateral_speed * k,
            acceleration: self.acceleration * k,
            braking: self.braking * k,
            turn: TurnParams {
                gain: self.turn.gain * k,
                idle_rate: self.turn.idle_rate * k,
                moving_rate: self.turn.moving_rate * k,
            },
            tilt: TiltParams {
                damping: self.tilt.damping * k,
                tracking: self.tilt.tracking * k,
                ..self.tilt
            },
        }
    }

    fn valid(&self) -> bool {
        [
            self.forward_speed,
            self.reverse_speed,
            self.lateral_speed,
            self.acceleration,
            self.braking,
            self.turn.gain,
            self.turn.idle_rate,
            self.turn.moving_rate,
            self.tilt.damping,
            self.tilt.tracking,
        ]
        .into_iter()
        .all(nonnegative)
            && [
                self.tilt.pitch_aim,
                self.tilt.pitch_forward,
                self.tilt.roll_lateral,
            ]
            .into_iter()
            .all(f32::is_finite)
    }
}

/// Opt-in rules of the character family. The default changes nothing; the module docs give the exact
/// order of operations.
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WalkerOptions {
    /// When gravity acts.
    pub gravity: GravityRule,
    /// The axes of the movement command.
    pub command: CommandFrame,
    /// How the command follows a slope.
    pub slope_command: SlopeCommand,
    /// How the control acceleration is limited.
    pub acceleration: AccelerationRule,
    /// Where the control change enters the integration.
    pub control_kick: ControlKick,
    /// Movement settings on the ground.
    pub ground: Option<ControlParams>,
    /// Movement settings without support at `v0.y >= 0`.
    pub rising: Option<ControlParams>,
    /// Movement settings without support at `v0.y < 0`.
    pub falling: Option<ControlParams>,
    /// What a jump does.
    pub jump: JumpRule,
    /// Drag while falling.
    pub fall_drag: FallDragRule,
    /// How a floor contact changes the velocity.
    pub contact: ContactRule,
    /// Terrain limits that are switched off.
    pub terrain: TerrainLimits,
    /// What the tick keeps about the facing.
    pub rotation: RotationRule,
    /// Accepted condition factors.
    pub condition: ConditionRule,
    /// Treatment of a non-finite start velocity.
    pub non_finite_velocity: NonFiniteVelocityRule,
}
impl WalkerOptions {
    /// Check every option's domain; [`super::WalkerParams::validate`] calls this.
    pub fn validate(&self) -> Result<(), WalkerError> {
        let sets = [self.ground, self.rising, self.falling]
            .iter()
            .flatten()
            .all(ControlParams::valid);
        let jump = match self.jump {
            JumpRule::SetVertical => true,
            JumpRule::Impulse {
                normal_weight,
                up_weight,
            } => nonnegative(normal_weight) && nonnegative(up_weight) && normal_weight + up_weight > 0.0,
        };
        let drag = match self.fall_drag {
            FallDragRule::None => true,
            FallDragRule::Vertical { coefficient } | FallDragRule::BodyUp { coefficient } => {
                nonnegative(coefficient)
            }
        };
        let contact = match self.contact {
            ContactRule::Level => true,
            ContactRule::Normal { rest_speed } => nonnegative(rest_speed),
        };
        let rotation = match self.rotation {
            RotationRule::YawAngle => true,
            RotationRule::Attitude {
                max_rate,
                tilt_up_weight,
            } => nonnegative(max_rate) && nonnegative(tilt_up_weight),
        };
        let condition = match self.condition {
            ConditionRule::Refuse => true,
            ConditionRule::Clamp { non_finite } => (0.0..=1.0).contains(&non_finite),
        };
        if sets && jump && drag && contact && rotation && condition {
            Ok(())
        } else {
            Err(WalkerError::BadParams)
        }
    }

    /// The condition factor a tick uses for `raw`, or `None` when the rule refuses it.
    #[must_use]
    pub fn condition_factor(&self, raw: f32) -> Option<f32> {
        match self.condition {
            ConditionRule::Refuse => nonnegative(raw).then_some(raw),
            ConditionRule::Clamp { non_finite } => Some(if (0.0..=1.0).contains(&raw) {
                raw
            } else if raw.is_finite() {
                det_clamp(raw, 0.0, 1.0)
            } else {
                non_finite
            }),
        }
    }

    /// The kicks carry a three-dimensional acceleration instead of gravity alone.
    pub(super) fn vector_kicks(&self) -> bool {
        self.control_kick == ControlKick::Split
            || self.fall_drag != FallDragRule::None
            || self.jump != JumpRule::SetVertical
    }

    /// The floor contact comes between the two kicks.
    pub(super) fn contact_between_kicks(&self) -> bool {
        self.gravity == GravityRule::Always || self.contact != ContactRule::Level
    }
}

/// Orientation and angular rates kept by [`RotationRule::Attitude`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WalkerAttitude {
    /// Body right axis in world space.
    pub right: Vec3,
    /// Body up axis in world space.
    pub up: Vec3,
    /// Body front axis in world space.
    pub front: Vec3,
    /// Rate about the up axis in rad/s; positive turns the front toward the right axis.
    pub yaw_rate: f32,
    /// Rate about the right axis in rad/s; positive raises the front.
    pub pitch_rate: f32,
    /// Rate about the front axis in rad/s; positive lowers the right side.
    pub roll_rate: f32,
}
impl WalkerAttitude {
    /// A level body facing `(sin yaw, 0, cos yaw)` with zero rates.
    #[must_use]
    pub fn level(yaw: f32, math: &dyn DetMath) -> Self {
        let s = DetMath::sin(math, yaw);
        let c = DetMath::cos(math, yaw);
        Self {
            right: Vec3::new(c, 0.0, -s),
            up: Vec3::Y,
            front: Vec3::new(s, 0.0, c),
            yaw_rate: 0.0,
            pitch_rate: 0.0,
            roll_rate: 0.0,
        }
    }

    /// The axes made orthonormal, front first, then right, then up; `None` when an axis is not finite
    /// or the front and up axes are parallel or have no length.
    pub(super) fn orthonormal(self, math: &dyn DetMath) -> Option<Self> {
        let front = unit(self.front, math)?;
        let right = unit(self.up.cross(front), math)?;
        Some(Self {
            right,
            up: front.cross(right),
            front,
            ..self
        })
    }

    pub(super) fn is_finite(&self) -> bool {
        finite(self.right)
            && finite(self.up)
            && finite(self.front)
            && [self.yaw_rate, self.pitch_rate, self.roll_rate]
                .into_iter()
                .all(f32::is_finite)
    }

    pub(super) fn save(&self, w: &mut DetWriter) {
        self.right.save(w);
        self.up.save(w);
        self.front.save(w);
        w.f32(self.yaw_rate);
        w.f32(self.pitch_rate);
        w.f32(self.roll_rate);
    }

    pub(super) fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            right: Vec3::load(r)?,
            up: Vec3::load(r)?,
            front: Vec3::load(r)?,
            yaw_rate: r.f32()?,
            pitch_rate: r.f32()?,
            roll_rate: r.f32()?,
        })
    }
}
impl StateHash for WalkerAttitude {
    fn hash_into(&self, m: &mut Mix) {
        self.right.hash_into(m);
        self.up.hash_into(m);
        self.front.hash_into(m);
        m.f32(self.yaw_rate);
        m.f32(self.pitch_rate);
        m.f32(self.roll_rate);
    }
}

/// The part of a tick's command that steers [`RotationRule::Attitude`].
#[derive(Clone, Copy)]
pub(super) struct Steering {
    /// Lateral command after the input limit.
    pub lateral: f32,
    /// Forward command after the input limit.
    pub forward: f32,
    pub turn: f32,
    pub aim: f32,
    /// The direction the body's up axis tracks.
    pub reference: Vec3,
    pub max_rate: f32,
    pub dt: f32,
}

/// One rotation tick from orthonormal start axes; `None` when the result is not a rotation.
pub(super) fn steer(
    start: WalkerAttitude,
    set: &ControlParams,
    s: Steering,
    math: &dyn DetMath,
) -> Option<WalkerAttitude> {
    let (r, u, f) = (start.right, start.up, start.front);
    let (q, t) = (s.lateral, s.forward);
    let cap = |rate: f32| det_clamp(rate, -s.max_rate, s.max_rate);
    let command = t * t + q * q;
    let blend = if command > 1.0 { 1.0 } else { command };
    let limit = set.turn.idle_rate + (set.turn.moving_rate - set.turn.idle_rate) * blend;
    let error = if limit > 0.0 {
        det_clamp(s.turn - start.yaw_rate / limit, -1.0, 1.0)
    } else if start.yaw_rate > 0.0 {
        -1.0
    } else if start.yaw_rate < 0.0 {
        1.0
    } else {
        0.0
    };
    let yaw = cap(start.yaw_rate + (error * set.turn.gain) * s.dt);
    let tilt = set.tilt;
    let (pitch, roll) = if tilt.tracking == 0.0 && tilt.damping == 0.0 {
        (start.pitch_rate, start.roll_rate)
    } else {
        let lean = (-s.reference.dot(f) - t * tilt.pitch_forward) + s.aim * tilt.pitch_aim;
        let bank = q * tilt.roll_lateral + s.reference.dot(r);
        (
            cap(start.pitch_rate + (lean * tilt.tracking - start.pitch_rate * tilt.damping) * s.dt),
            cap(start.roll_rate + (bank * tilt.tracking - start.roll_rate * tilt.damping) * s.dt),
        )
    };
    let (sy, cy) = sine_cosine(yaw * s.dt, math);
    let (sp, cp) = sine_cosine(pitch * s.dt, math);
    let (sr, cr) = sine_cosine(roll * s.dt, math);
    let (f, r) = (f.scale(cy) + r.scale(sy), r.scale(cy) - f.scale(sy));
    let (f, u) = (f.scale(cp) + u.scale(sp), u.scale(cp) - f.scale(sp));
    let (r, u) = (r.scale(cr) - u.scale(sr), u.scale(cr) + r.scale(sr));
    WalkerAttitude {
        right: r,
        up: u,
        front: f,
        yaw_rate: yaw,
        pitch_rate: pitch,
        roll_rate: roll,
    }
    .orthonormal(math)
}

fn sine_cosine(angle: f32, math: &dyn DetMath) -> (f32, f32) {
    if angle.abs() <= 0.5 {
        DetMath::sin_cos_taylor_small(math, angle)
    } else {
        (DetMath::sin(math, angle), DetMath::cos(math, angle))
    }
}

/// `a*(1/sqrt(dot(a,a)))`, or `None` for a vector without a usable finite length.
pub(super) fn unit(a: Vec3, math: &dyn DetMath) -> Option<Vec3> {
    let l2 = a.dot(a);
    if l2.is_finite() && l2 >= f32::MIN_POSITIVE {
        Some(a.scale(1.0 / DetMath::sqrt(math, l2)))
    } else {
        None
    }
}
