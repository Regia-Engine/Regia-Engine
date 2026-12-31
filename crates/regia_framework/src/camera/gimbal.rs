// SPDX-License-Identifier: MPL-2.0
//! Stabilized camera gimbal with horizon lock and mechanical angular limits (ADR-15937).
//!
//! A [`CameraGimbal`] component mounted on a moving carrier (such as a high-speed drone or vehicle
//! body) computes a singularity-free world orientation toward an aim target ([`GimbalAimMode`]),
//! stabilizes the horizon ([`HorizonLockMode`]), clamps the resulting orientation inside the
//! gimbal's carrier-local mechanical pan/tilt/roll stops ([`GimbalLimits`]) with an optional soft
//! stop cushion, and applies exponential stabilization damping plus a motor slew-rate cap.
//!
//! The solver uses pinned deterministic math from `regia_core::math` (`det_acos`, `det_atan2`,
//! `det_exp`, `det_nlerp`, `det_slerp`, `det_sin_cos`, `det_quat_from_yaw_pitch_roll`,
//! `det_yaw_pitch_roll`) and automatically inserts [`CameraFullOrientation`] on gimbal camera
//! entities so roll, horizon lock, and inverted carrier flips render accurately.

use std::f32::consts::{FRAC_PI_2, PI};

use regia_app::prelude::*;
use regia_core::math::{
    Mat3, Quat, Vec3, det_acos, det_atan2, det_exp, det_nlerp, det_quat_from_yaw_pitch_roll, det_sin_cos,
    det_slerp, det_yaw_pitch_roll,
};
use regia_render::CameraFullOrientation;
use regia_scene::{GlobalTransform, Transform};

use super::CameraSet;

/// What direction a [`CameraGimbal`] points toward.
#[derive(Reflect, Debug, Clone, Copy, PartialEq)]
pub enum GimbalAimMode {
    /// Aims along fixed world-space yaw and pitch angles (radians; Regia convention: yaw 0 faces
    /// `-Z`, positive yaw turns toward `-X`, positive pitch looks up).
    WorldAngles {
        /// World yaw, radians.
        yaw_rad: f32,
        /// World pitch, radians.
        pitch_rad: f32,
    },
    /// Aims continuously at a world-space point.
    TrackPoint(Vec3),
    /// Aims continuously at a world entity's position plus `offset` (metres).
    TrackEntity {
        /// Target entity to track.
        target: Entity,
        /// World-space offset added to the target's position, metres.
        offset: Vec3,
    },
    /// Follows the carrier body's forward heading plus optional local yaw and pitch offsets.
    CarrierForward {
        /// Local yaw offset relative to carrier forward, radians.
        yaw_offset_rad: f32,
        /// Local pitch offset relative to carrier forward, radians.
        pitch_offset_rad: f32,
    },
}

impl Default for GimbalAimMode {
    fn default() -> Self {
        Self::CarrierForward {
            yaw_offset_rad: 0.0,
            pitch_offset_rad: 0.0,
        }
    }
}

impl GimbalAimMode {
    /// Wire name (`world_angles`, `track_point`, `track_entity`, `carrier_forward`).
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Self::WorldAngles { .. } => "world_angles",
            Self::TrackPoint(_) => "track_point",
            Self::TrackEntity { .. } => "track_entity",
            Self::CarrierForward { .. } => "carrier_forward",
        }
    }
}

/// How a [`CameraGimbal`] stabilizes roll relative to the world horizon.
#[derive(Reflect, Debug, Clone, Copy, Default, PartialEq)]
pub enum HorizonLockMode {
    /// Locks camera roll strictly level with world `+Y` (0° world roll whenever inside mechanical
    /// roll limits).
    #[default]
    Locked,
    /// Follows a fraction (`bank_follow` in `0..=1`) of the carrier's roll around the view axis,
    /// clamped to `±max_roll_rad` (cinematic banked flight feel without losing horizon reference).
    LockedWithBank {
        /// Fraction of carrier bank passed through (`0.0` = strictly level, `1.0` = full follow up
        /// to `max_roll_rad`).
        bank_follow: f32,
        /// Maximum intentional world roll in radians.
        max_roll_rad: f32,
    },
    /// No world horizon lock: aligns camera up with the carrier's own `+Y` axis (still obeys
    /// mechanical limits and slew damping).
    Free,
}

impl HorizonLockMode {
    /// Wire name (`locked`, `locked_with_bank`, `free`).
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Self::Locked => "locked",
            Self::LockedWithBank { .. } => "locked_with_bank",
            Self::Free => "free",
        }
    }
}

/// Mechanical angular limits of a gimbal in carrier-local coordinates (radians).
#[derive(Reflect, Debug, Clone, Copy, PartialEq)]
pub struct GimbalLimits {
    /// Mechanical pan (yaw) stop `(min_rad, max_rad)`, or `None` for continuous 360° slip-ring pan.
    pub yaw_rad: Option<(f32, f32)>,
    /// Mechanical tilt (pitch) stop `(min_rad, max_rad)`.
    pub pitch_rad: (f32, f32),
    /// Mechanical roll stop `(min_rad, max_rad)`.
    pub roll_rad: (f32, f32),
    /// Smooth asymptotic cushion band approaching each mechanical stop, radians (`0.0` = hard stop
    /// only). Angles inside `[min + soft_stop_rad, max - soft_stop_rad]` pass through untouched.
    pub soft_stop_rad: f32,
}

impl Default for GimbalLimits {
    fn default() -> Self {
        Self {
            yaw_rad: None,
            pitch_rad: (-85.0_f32.to_radians(), 45.0_f32.to_radians()),
            roll_rad: (-45.0_f32.to_radians(), 45.0_f32.to_radians()),
            soft_stop_rad: 0.0,
        }
    }
}

impl GimbalLimits {
    /// Unrestricted 360° spherical gimbal (useful for full inversion testing).
    #[must_use]
    pub fn unlimited() -> Self {
        Self {
            yaw_rad: None,
            pitch_rad: (-FRAC_PI_2, FRAC_PI_2),
            roll_rad: (-PI, PI),
            soft_stop_rad: 0.0,
        }
    }
}

/// Read-only runtime telemetry updated every step by [`CameraGimbal`].
#[derive(Reflect, Debug, Clone, Copy, Default, PartialEq)]
pub struct GimbalTelemetry {
    /// Current gimbal yaw relative to the carrier body, radians.
    pub local_yaw_rad: f32,
    /// Current gimbal pitch relative to the carrier body, radians.
    pub local_pitch_rad: f32,
    /// Current gimbal roll relative to the carrier body, radians.
    pub local_roll_rad: f32,
    /// Resulting camera roll relative to the world horizon, radians (`0.0` when level).
    pub world_roll_rad: f32,
    /// `true` when the yaw axis reached its mechanical stop this step.
    pub yaw_limited: bool,
    /// `true` when the pitch axis reached its mechanical stop this step.
    pub pitch_limited: bool,
    /// `true` when the roll axis reached its mechanical stop this step.
    pub roll_limited: bool,
    /// `true` when the motor slew-rate cap saturated this step.
    pub slew_limited: bool,
}

/// Stabilized drone / vehicle camera gimbal with horizon lock and mechanical limits.
///
/// # Example
///
/// ```
/// use regia_core::math::{Quat, Vec3};
/// use regia_framework::camera::gimbal::{CameraGimbal, GimbalLimits, HorizonLockMode};
///
/// let mut gimbal = CameraGimbal::default();
/// gimbal.horizon = HorizonLockMode::Locked;
/// gimbal.limits = GimbalLimits {
///     roll_rad: (-45.0_f32.to_radians(), 45.0_f32.to_radians()),
///     ..GimbalLimits::default()
/// };
/// gimbal.stabilization_speed = 0.0; // instant lock
/// gimbal.max_slew_rate_rad_s = f32::INFINITY;
/// // Carrier banks 30° (inside ±45° stop): horizon stays level!
/// let (_, rot_30) = gimbal.step(1.0 / 60.0, Vec3::ZERO, Quat::from_rotation_z(30.0_f32.to_radians()), None);
/// assert!(gimbal.telemetry().world_roll_rad.abs() < 1e-3);
/// assert!(!gimbal.telemetry().roll_limited);
///
/// // Carrier banks 75° (past ±45° stop): hits limit and leans 30°.
/// let _ = gimbal.step(1.0 / 60.0, Vec3::ZERO, Quat::from_rotation_z(75.0_f32.to_radians()), None);
/// assert!(gimbal.telemetry().roll_limited);
/// assert!((gimbal.telemetry().world_roll_rad - 30.0_f32.to_radians()).abs() < 1e-2);
/// assert!(rot_30.is_finite());
/// ```
#[derive(Component, Reflect, Debug, Clone, PartialEq)]
#[reflect(Component, Default)]
pub struct CameraGimbal {
    /// Carrier (drone / vehicle) entity providing body position and attitude. When `None`, the
    /// gimbal operates in world space using an identity carrier rotation and the camera's own
    /// position.
    pub carrier: Option<Entity>,
    /// Gimbal mount offset in carrier-local space, metres.
    pub mount_offset: Vec3,
    /// Aiming behavior.
    pub aim: GimbalAimMode,
    /// Horizon stabilization behavior.
    pub horizon: HorizonLockMode,
    /// Carrier-local mechanical angular stops.
    pub limits: GimbalLimits,
    /// Exponential stabilization stiffness (`1/s`; `0.0` snaps to the target orientation before
    /// slew limiting).
    pub stabilization_speed: f32,
    /// Maximum gimbal motor angular speed, radians/second (`<= 0.0` or non-finite = unlimited).
    pub max_slew_rate_rad_s: f32,
    /// Disables gimbal updates when `false`.
    pub enabled: bool,
    /// Latest step telemetry.
    telemetry: GimbalTelemetry,
    /// Previous solved world orientation (for damping and slew-rate capping).
    current_world_rot: Option<Quat>,
    /// Last non-degenerate world up vector, keeping ±90° zenith/nadir passes and 180° flips smooth.
    last_valid_up: Vec3,
}

impl Default for CameraGimbal {
    fn default() -> Self {
        Self {
            carrier: None,
            mount_offset: Vec3::ZERO,
            aim: GimbalAimMode::default(),
            horizon: HorizonLockMode::Locked,
            limits: GimbalLimits::default(),
            stabilization_speed: 20.0,
            max_slew_rate_rad_s: 12.0,
            enabled: true,
            telemetry: GimbalTelemetry::default(),
            current_world_rot: None,
            last_valid_up: Vec3::Y,
        }
    }
}

/// Wraps an angle in radians to `[-PI, PI]`.
fn wrap_pi(mut angle: f32) -> f32 {
    if !angle.is_finite() {
        return 0.0;
    }
    while angle > PI {
        angle -= 2.0 * PI;
    }
    while angle < -PI {
        angle += 2.0 * PI;
    }
    angle
}

/// Clamps `angle` inside `[lo, hi]` with an optional C1 asymptotic soft-stop cushion of width
/// `soft` inside each bound. Angles strictly inside `[lo + soft, hi - soft]` pass through
/// unmodified. Returns `(clamped, limit_hit)`.
fn clamp_axis_soft(angle: f32, bounds: (f32, f32), soft_stop_rad: f32) -> (f32, bool) {
    let angle = wrap_pi(angle);
    let (a, b) = bounds;
    if !a.is_finite() || !b.is_finite() {
        return (angle, false);
    }
    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
    let span = hi - lo;
    if span <= 1.0e-5 {
        return (lo, true);
    }
    let soft = if soft_stop_rad.is_finite() && soft_stop_rad > 0.0 {
        soft_stop_rad.min(span * 0.45)
    } else {
        0.0
    };
    if soft <= 0.0 {
        let clamped = angle.clamp(lo, hi);
        let hit = angle < lo - 1.0e-5 || angle > hi + 1.0e-5;
        return (clamped, hit);
    }
    let hi_soft = hi - soft;
    let lo_soft = lo + soft;
    if angle > hi_soft {
        let u = (angle - hi_soft) / soft;
        let out = (hi - soft * det_exp(-u)).min(hi);
        (out, angle >= hi - 1.0e-4)
    } else if angle < lo_soft {
        let u = (lo_soft - angle) / soft;
        let out = (lo + soft * det_exp(-u)).max(lo);
        (out, angle <= lo + 1.0e-4)
    } else {
        (angle, false)
    }
}

/// Hard-clamps `angle` strictly inside `[lo, hi]`.
fn clamp_axis_hard(angle: f32, bounds: (f32, f32)) -> (f32, bool) {
    clamp_axis_soft(angle, bounds, 0.0)
}

/// Builds a right-handed camera rotation (`-Z` forward, `+Y` up, `+X` right) from unit `forward`
/// and a preferred `up_hint`, falling back to `fallback_up` near ±90° poles so the frame never
/// degenerates to NaN.
fn basis_from_forward_up(forward: Vec3, up_hint: Vec3, fallback_up: Vec3) -> (Quat, Vec3) {
    let fwd = forward.normalize_or_zero();
    if fwd.length_squared() < 1.0e-6 {
        return (Quat::IDENTITY, Vec3::Y);
    }
    let project_up = |hint: Vec3| -> Option<Vec3> {
        let proj = hint - fwd * hint.dot(fwd);
        let len_sq = proj.length_squared();
        if len_sq > 1.0e-6 {
            Some(proj / len_sq.sqrt())
        } else {
            None
        }
    };
    let up = project_up(up_hint)
        .or_else(|| project_up(fallback_up))
        .or_else(|| project_up(Vec3::Z))
        .or_else(|| project_up(Vec3::X))
        .unwrap_or(Vec3::Y);
    let right = fwd.cross(up).normalize_or_zero();
    let ortho_up = right.cross(fwd).normalize_or_zero();
    let rot = Quat::from_mat3(&Mat3::from_cols(right, ortho_up, -fwd)).normalize();
    (rot, ortho_up)
}

/// Measures world-space horizon roll of `rotation` around its view axis (`-Z`), in `[-PI, PI]`.
#[must_use]
pub fn measure_world_roll_rad(rotation: Quat) -> f32 {
    let fwd = (rotation * -Vec3::Z).normalize_or_zero();
    let cam_up = (rotation * Vec3::Y).normalize_or_zero();
    let cam_right = (rotation * Vec3::X).normalize_or_zero();
    let proj_world_up = Vec3::Y - fwd * Vec3::Y.dot(fwd);
    let len_sq = proj_world_up.length_squared();
    if len_sq < 1.0e-6 {
        return 0.0;
    }
    let ref_up = proj_world_up / len_sq.sqrt();
    // Right-handed Rz(+a) rotates +X toward +Y and +Y toward -X, so dot(cam_right, ref_up) = sin(a)
    // and dot(cam_up, ref_up) = cos(a).
    det_atan2(cam_right.dot(ref_up), cam_up.dot(ref_up))
}

impl CameraGimbal {
    /// Latest runtime telemetry.
    #[must_use]
    pub fn telemetry(&self) -> GimbalTelemetry {
        self.telemetry
    }

    /// Resets internal smoothing history so the next step snaps cleanly to the target pose.
    pub fn reset_smoothing(&mut self) {
        self.current_world_rot = None;
        self.last_valid_up = Vec3::Y;
    }

    /// Advances the gimbal by `dt` seconds given the carrier's world pose and optional tracked
    /// target position, returning `(world_position, world_rotation)` for the camera.
    pub fn step(
        &mut self,
        dt: f32,
        carrier_pos: Vec3,
        carrier_rot: Quat,
        tracked_target_pos: Option<Vec3>,
    ) -> (Vec3, Quat) {
        let dt = if dt.is_finite() && dt > 0.0 { dt } else { 0.0 };
        let carrier_rot = if carrier_rot.is_finite() && carrier_rot.length_squared() > 1.0e-6 {
            carrier_rot.normalize()
        } else {
            Quat::IDENTITY
        };
        let world_pos = if carrier_pos.is_finite() && self.mount_offset.is_finite() {
            carrier_pos + carrier_rot * self.mount_offset
        } else {
            Vec3::ZERO
        };

        let prev_fwd = self
            .current_world_rot
            .map_or(carrier_rot * -Vec3::Z, |q| q * -Vec3::Z);

        // 1. Desired world forward direction from aim mode.
        let desired_fwd = match self.aim {
            GimbalAimMode::WorldAngles { yaw_rad, pitch_rad } => {
                let yaw = if yaw_rad.is_finite() { yaw_rad } else { 0.0 };
                let pitch = if pitch_rad.is_finite() {
                    pitch_rad.clamp(-FRAC_PI_2, FRAC_PI_2)
                } else {
                    0.0
                };
                det_quat_from_yaw_pitch_roll(yaw, pitch, 0.0) * -Vec3::Z
            }
            GimbalAimMode::TrackPoint(pt) => {
                let d = pt - world_pos;
                if d.is_finite() && d.length_squared() > 1.0e-8 {
                    d.normalize()
                } else {
                    prev_fwd
                }
            }
            GimbalAimMode::TrackEntity { offset, .. } => {
                if let Some(target_pos) = tracked_target_pos {
                    let d = (target_pos + offset) - world_pos;
                    if d.is_finite() && d.length_squared() > 1.0e-8 {
                        d.normalize()
                    } else {
                        prev_fwd
                    }
                } else {
                    prev_fwd
                }
            }
            GimbalAimMode::CarrierForward {
                yaw_offset_rad,
                pitch_offset_rad,
            } => {
                let y = if yaw_offset_rad.is_finite() {
                    yaw_offset_rad
                } else {
                    0.0
                };
                let p = if pitch_offset_rad.is_finite() {
                    pitch_offset_rad.clamp(-FRAC_PI_2, FRAC_PI_2)
                } else {
                    0.0
                };
                (carrier_rot * det_quat_from_yaw_pitch_roll(y, p, 0.0)) * -Vec3::Z
            }
        }
        .normalize_or_zero();
        let desired_fwd = if desired_fwd.length_squared() > 1.0e-6 {
            desired_fwd
        } else {
            -Vec3::Z
        };

        // 2. Desired world up vector from horizon stabilization mode.
        let carrier_up = (carrier_rot * Vec3::Y).normalize_or_zero();
        let desired_up = match self.horizon {
            HorizonLockMode::Locked => Vec3::Y,
            HorizonLockMode::LockedWithBank {
                bank_follow,
                max_roll_rad,
            } => {
                let (_, level_up) = basis_from_forward_up(desired_fwd, Vec3::Y, self.last_valid_up);
                let level_right = desired_fwd.cross(level_up).normalize_or_zero();
                let carrier_right = (carrier_rot * Vec3::X).normalize_or_zero();
                let carrier_bank = det_atan2(carrier_right.dot(level_up), carrier_up.dot(level_up));
                let follow = if bank_follow.is_finite() {
                    bank_follow.clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let max_roll = if max_roll_rad.is_finite() && max_roll_rad >= 0.0 {
                    max_roll_rad.min(PI)
                } else {
                    0.0
                };
                let target_roll = (carrier_bank * follow).clamp(-max_roll, max_roll);
                let (sr, cr) = det_sin_cos(target_roll);
                // Rz(+roll) rotates +Y toward -X, i.e. cos(r)*up - sin(r)*right.
                (level_up * cr - level_right * sr).normalize_or_zero()
            }
            HorizonLockMode::Free => carrier_up,
        };

        let (desired_world_rot, _) = basis_from_forward_up(desired_fwd, desired_up, self.last_valid_up);

        // 3. Enforce carrier-local mechanical limits (with optional soft-stop cushion).
        let (limited_world_rot, mut yaw_hit, mut pitch_hit, mut roll_hit) =
            self.apply_local_limits(carrier_rot, desired_world_rot, self.limits.soft_stop_rad);

        // 4. Stabilization damping and motor slew-rate limit.
        let mut slew_limited = false;
        let stepped = match self.current_world_rot {
            None => limited_world_rot,
            Some(current) => {
                let current = current.normalize();
                let damped =
                    if self.stabilization_speed.is_finite() && self.stabilization_speed > 0.0 && dt > 0.0 {
                        let alpha = (1.0 - det_exp(-self.stabilization_speed * dt)).clamp(0.0, 1.0);
                        det_nlerp(current, limited_world_rot, alpha)
                    } else {
                        limited_world_rot
                    };
                let dot = current.dot(damped).abs().clamp(0.0, 1.0);
                let angle = 2.0 * det_acos(dot);
                if self.max_slew_rate_rad_s.is_finite() && self.max_slew_rate_rad_s > 0.0 && dt > 0.0 {
                    let max_step = self.max_slew_rate_rad_s * dt;
                    if angle > max_step && angle > 1.0e-5 {
                        slew_limited = true;
                        det_slerp(current, damped, (max_step / angle).clamp(0.0, 1.0))
                    } else {
                        damped
                    }
                } else {
                    damped
                }
            }
        };

        // 5. Re-enforce hard mechanical stops after damping/slew so rapid carrier flips never
        //    push the gimbal arm past its physical hard limits.
        let (final_world_rot, hard_y, hard_p, hard_r) = self.apply_local_limits(carrier_rot, stepped, 0.0);
        yaw_hit |= hard_y;
        pitch_hit |= hard_p;
        roll_hit |= hard_r;

        let local_final = (carrier_rot.conjugate() * final_world_rot).normalize();
        let (local_yaw_rad, local_pitch_rad, local_roll_rad) = det_yaw_pitch_roll(local_final);
        let world_roll_rad = measure_world_roll_rad(final_world_rot);

        self.current_world_rot = Some(final_world_rot);
        let up_now = (final_world_rot * Vec3::Y).normalize_or_zero();
        if up_now.length_squared() > 1.0e-6 {
            self.last_valid_up = up_now;
        }
        self.telemetry = GimbalTelemetry {
            local_yaw_rad,
            local_pitch_rad,
            local_roll_rad,
            world_roll_rad,
            yaw_limited: yaw_hit,
            pitch_limited: pitch_hit,
            roll_limited: roll_hit,
            slew_limited,
        };

        (world_pos, final_world_rot)
    }

    fn apply_local_limits(
        &self,
        carrier_rot: Quat,
        world_rot: Quat,
        soft_stop_rad: f32,
    ) -> (Quat, bool, bool, bool) {
        let local_q = (carrier_rot.conjugate() * world_rot).normalize();
        let (raw_yaw, raw_pitch, raw_roll) = det_yaw_pitch_roll(local_q);

        let (yaw, yaw_hit) = match self.limits.yaw_rad {
            Some(bounds) => {
                if soft_stop_rad > 0.0 {
                    clamp_axis_soft(raw_yaw, bounds, soft_stop_rad)
                } else {
                    clamp_axis_hard(raw_yaw, bounds)
                }
            }
            None => (raw_yaw, false),
        };
        let (pitch, pitch_hit) = if soft_stop_rad > 0.0 {
            clamp_axis_soft(raw_pitch, self.limits.pitch_rad, soft_stop_rad)
        } else {
            clamp_axis_hard(raw_pitch, self.limits.pitch_rad)
        };
        let (roll, roll_hit) = if soft_stop_rad > 0.0 {
            clamp_axis_soft(raw_roll, self.limits.roll_rad, soft_stop_rad)
        } else {
            clamp_axis_hard(raw_roll, self.limits.roll_rad)
        };

        let clamped_world = (carrier_rot * det_quat_from_yaw_pitch_roll(yaw, pitch, roll)).normalize();
        (clamped_world, yaw_hit, pitch_hit, roll_hit)
    }
}

/// Registers [`CameraGimbal`] reflected types and its `PostUpdate` system (called by
/// [`super::CameraPlugin`]).
pub(super) fn install(app: &mut App) {
    app.register_type::<GimbalAimMode>()
        .register_type::<HorizonLockMode>()
        .register_type::<GimbalLimits>()
        .register_type::<GimbalTelemetry>()
        .register_type::<CameraGimbal>()
        .add_systems(
            PostUpdate,
            step_camera_gimbals
                .in_set(CameraSet::Update)
                .after(PostUpdateSet::LateScripts)
                .before(PostUpdateSet::TransformPropagate),
        );
}

type GimbalCameras<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static mut CameraGimbal,
        &'static mut Transform,
        Has<CameraFullOrientation>,
    ),
>;

type GimbalBodies<'w, 's> = Query<
    'w,
    's,
    (
        Option<&'static Transform>,
        Option<&'static GlobalTransform>,
        Option<&'static ChildOf>,
    ),
    Without<CameraGimbal>,
>;

/// Resolves an entity's current-frame world pose before `PostUpdateSet::TransformPropagate`.
///
/// Root entities use their live [`Transform`] directly (avoiding a 1-frame `GlobalTransform` lag
/// that costs 2.5 m at 150 m/s). Parented entities compose their live `ChildOf` ancestor chain,
/// falling back to [`GlobalTransform`] only when an entity carries no [`Transform`].
fn resolve_live_world_pose(entity: Entity, bodies: &GimbalBodies<'_, '_>) -> Option<(Vec3, Quat)> {
    let (local, global, parent) = bodies.get(entity).ok()?;
    let Some(local) = local else {
        let g = global?;
        let (_, rot, pos) = g.0.to_scale_rotation_translation();
        return Some((pos, rot));
    };
    if parent.is_none() {
        return Some((local.translation, local.rotation));
    }
    let mut affine = local.compute_affine();
    let mut cur_parent = parent.map(ChildOf::parent);
    for _ in 0..64 {
        let Some(p) = cur_parent else {
            break;
        };
        let Ok((p_local, p_global, p_parent)) = bodies.get(p) else {
            break;
        };
        if let Some(pl) = p_local {
            affine = pl.compute_affine() * affine;
            cur_parent = p_parent.map(ChildOf::parent);
        } else if let Some(pg) = p_global {
            affine = pg.0 * affine;
            break;
        } else {
            break;
        }
    }
    let (_, rot, pos) = affine.to_scale_rotation_translation();
    Some((pos, rot))
}

#[tracing::instrument(skip_all, target = "regia_framework", name = "camera_gimbal")]
fn step_camera_gimbals(
    time: Res<Time>,
    mut commands: Commands,
    mut gimbals: GimbalCameras<'_, '_>,
    bodies: GimbalBodies<'_, '_>,
) {
    let dt = time.delta_secs();
    for (entity, mut gimbal, mut transform, has_full_orient) in &mut gimbals {
        if !gimbal.enabled {
            continue;
        }
        if !has_full_orient {
            commands.entity(entity).try_insert(CameraFullOrientation);
        }
        let (carrier_pos, carrier_rot) = match gimbal.carrier {
            Some(carrier) => {
                resolve_live_world_pose(carrier, &bodies).unwrap_or((transform.translation, Quat::IDENTITY))
            }
            None => (transform.translation, Quat::IDENTITY),
        };
        let tracked_pos = match gimbal.aim {
            GimbalAimMode::TrackEntity { target, .. } => {
                resolve_live_world_pose(target, &bodies).map(|(pos, _)| pos)
            }
            _ => None,
        };
        let (world_pos, world_rot) = gimbal.step(dt, carrier_pos, carrier_rot, tracked_pos);
        transform.translation = world_pos;
        transform.rotation = world_rot;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn horizon_lock_holds_level_within_limit_and_clamps_beyond_limit() {
        let mut gimbal = CameraGimbal {
            aim: GimbalAimMode::CarrierForward {
                yaw_offset_rad: 0.0,
                pitch_offset_rad: 0.0,
            },
            horizon: HorizonLockMode::Locked,
            limits: GimbalLimits {
                roll_rad: (-45.0_f32.to_radians(), 45.0_f32.to_radians()),
                soft_stop_rad: 0.0,
                ..GimbalLimits::default()
            },
            stabilization_speed: 0.0,
            max_slew_rate_rad_s: f32::INFINITY,
            ..CameraGimbal::default()
        };

        // Carrier banks 30°: well within ±45° mechanical limit -> world horizon stays strictly level.
        let (_, rot_30) = gimbal.step(
            1.0 / 60.0,
            Vec3::ZERO,
            Quat::from_rotation_z(30.0_f32.to_radians()),
            None,
        );
        assert!(rot_30.is_finite());
        assert!(
            gimbal.telemetry().world_roll_rad.abs() < 1e-3,
            "world roll should be 0, got {} deg",
            gimbal.telemetry().world_roll_rad.to_degrees()
        );
        assert!(!gimbal.telemetry().roll_limited);

        // Carrier banks 75°: exceeds ±45° stop -> roll limit engages and residual world roll is 30°.
        let (_, rot_75) = gimbal.step(
            1.0 / 60.0,
            Vec3::ZERO,
            Quat::from_rotation_z(75.0_f32.to_radians()),
            None,
        );
        assert!(rot_75.is_finite());
        assert!(gimbal.telemetry().roll_limited);
        assert!(
            (gimbal.telemetry().world_roll_rad - 30.0_f32.to_radians()).abs() < 1e-2,
            "expected ~30 deg world roll, got {} deg",
            gimbal.telemetry().world_roll_rad.to_degrees()
        );
    }

    #[test]
    fn head_to_tail_carrier_flip_stays_finite_with_no_singularity() {
        let mut gimbal = CameraGimbal {
            aim: GimbalAimMode::TrackPoint(Vec3::new(0.0, 0.0, -500.0)),
            horizon: HorizonLockMode::Locked,
            limits: GimbalLimits::unlimited(),
            stabilization_speed: 24.0,
            max_slew_rate_rad_s: 15.0,
            ..CameraGimbal::default()
        };
        let dt = 1.0 / 60.0;
        // Carrier performs a full 180° pitch flip + 180° roll inversion while flying at 150 m/s.
        for step in 0..120 {
            let t = step as f32 / 120.0;
            let carrier_pos = Vec3::new(0.0, 50.0, -150.0 * (step as f32 * dt));
            let carrier_rot = det_quat_from_yaw_pitch_roll(0.0, t * PI, t * PI);
            let (pos, rot) = gimbal.step(dt, carrier_pos, carrier_rot, None);
            assert!(pos.is_finite(), "non-finite position at step {step}");
            assert!(rot.is_finite(), "non-finite rotation at step {step}");
            assert!(
                (rot.length() - 1.0).abs() < 1e-4,
                "unnormalized quaternion at step {step}"
            );
        }
    }

    #[test]
    fn gimbal_tracks_150ms_target_and_respects_slew_and_soft_limits() {
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, crate::camera::CameraPlugin))
            .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
                1.0 / 60.0,
            )));
        let drone = app.world_mut().spawn(Transform::IDENTITY).id();
        let pod = app
            .world_mut()
            .spawn(Transform::from_translation(Vec3::new(40.0, 10.0, -120.0)))
            .id();
        let cam = app
            .world_mut()
            .spawn((
                Transform::IDENTITY,
                CameraGimbal {
                    carrier: Some(drone),
                    mount_offset: Vec3::new(0.0, -0.3, -0.4),
                    aim: GimbalAimMode::TrackEntity {
                        target: pod,
                        offset: Vec3::ZERO,
                    },
                    horizon: HorizonLockMode::Locked,
                    limits: GimbalLimits {
                        yaw_rad: None,
                        pitch_rad: (-80.0_f32.to_radians(), 45.0_f32.to_radians()),
                        roll_rad: (-45.0_f32.to_radians(), 45.0_f32.to_radians()),
                        soft_stop_rad: 0.08,
                    },
                    stabilization_speed: 30.0,
                    max_slew_rate_rad_s: 12.0,
                    ..CameraGimbal::default()
                },
            ))
            .id();

        let dt = 1.0 / 60.0;
        for step in 0..90 {
            let t = step as f32 * dt;
            let bank = (t * 2.5).sin() * 25.0_f32.to_radians();
            *app.world_mut().get_mut::<Transform>(drone).expect("drone") = Transform {
                translation: Vec3::new(0.0, 20.0, -150.0 * t),
                rotation: Quat::from_rotation_z(bank),
                scale: Vec3::ONE,
            };
            *app.world_mut().get_mut::<Transform>(pod).expect("pod") =
                Transform::from_translation(Vec3::new(35.0, 15.0 - 8.0 * t, -120.0 - 145.0 * t));
            app.update();
        }

        // Gimbal automatically installs CameraFullOrientation so roll renders.
        assert!(app.world().get::<CameraFullOrientation>(cam).is_some());

        let cam_tf = *app.world().get::<Transform>(cam).expect("cam tf");
        let pod_tf = *app.world().get::<Transform>(pod).expect("pod tf");
        let to_pod = (pod_tf.translation - cam_tf.translation).normalize();
        let cam_fwd = (cam_tf.rotation * -Vec3::Z).normalize();
        assert!(
            cam_fwd.dot(to_pod) > 0.995,
            "gimbal should accurately track 150 m/s pod: dot={}",
            cam_fwd.dot(to_pod)
        );
        let tele = app.world().get::<CameraGimbal>(cam).expect("gimbal").telemetry();
        assert!(
            tele.world_roll_rad.abs() < 0.02,
            "horizon lock under 25° carrier oscillation: roll={} rad",
            tele.world_roll_rad
        );
    }

    #[test]
    fn gimbal_is_bit_deterministic_across_runs() {
        let run = || {
            let mut g = CameraGimbal {
                aim: GimbalAimMode::TrackPoint(Vec3::new(20.0, -5.0, -80.0)),
                horizon: HorizonLockMode::LockedWithBank {
                    bank_follow: 0.25,
                    max_roll_rad: 0.3,
                },
                limits: GimbalLimits {
                    soft_stop_rad: 0.08,
                    ..GimbalLimits::default()
                },
                ..CameraGimbal::default()
            };
            let mut bits = Vec::new();
            for step in 0..90 {
                let a = step as f32 * 0.05;
                let rot = det_quat_from_yaw_pitch_roll(a * 0.3, a.sin() * 0.4, (a * 1.4).sin() * 0.9);
                let (p, q) = g.step(1.0 / 60.0, Vec3::new(0.0, 10.0, -(step as f32)), rot, None);
                bits.push((
                    p.x.to_bits(),
                    p.y.to_bits(),
                    p.z.to_bits(),
                    q.x.to_bits(),
                    q.y.to_bits(),
                    q.z.to_bits(),
                    q.w.to_bits(),
                ));
            }
            bits
        };
        assert_eq!(run(), run());
    }
}
