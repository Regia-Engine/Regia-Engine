// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2021 Jorrit Rouwe
// Ported from Jolt Physics (https://github.com/jrouwe/JoltPhysics, commit 879106b09be5a88bc68a6316ee5acabd5d28934b),
// Jolt/Physics/Constraints/PathConstraintPath.h, PathConstraintPathHermite.{h,cpp} and
// PathConstraint.{h,cpp}, MIT licence.
//! The path joint and its piecewise cubic Hermite spline path.

use super::part::{
    AnglePart, AxisGeom, AxisPart, MotorRow, RotationEulerPart, quat_from_basis, substep_prep,
};
use super::{
    Field, JointContext, JointDef, JointError, MotorSettings, MotorState, Prep, SpringSettings, saved_fields,
};
use crate::constants::PI;
use crate::det_math::DetMath;
use crate::float::det_clamp;
use crate::hash::{Mix, StateHash};
use crate::linalg::{Quaternion, TINY_SQ, Vec3, mul_add, sqrt};
use crate::solver::BodyState;
use crate::state::{DetReader, DetStateError, DetWriter};

/// Coarse samples per Hermite segment when searching for the closest point on the path.
const COARSE_SAMPLES_PER_SEG: usize = 8;
/// Local refinement iterations (golden-section / bisection) per closest-point query.
const REFINE_ITERS: usize = 12;

/// One control point on a cubic Hermite spline path (Jolt's `PathConstraintPathHermite::Point`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PathPoint {
    /// Position of the control point in path-local space (body A's joint frame).
    pub position: Vec3,
    /// Tangent vector at this control point.
    pub tangent: Vec3,
    /// Up/normal vector at this control point.
    pub normal: Vec3,
}

impl Default for PathPoint {
    fn default() -> Self {
        Self {
            position: Vec3::ZERO,
            tangent: Vec3::X,
            normal: Vec3::Y,
        }
    }
}

impl PathPoint {
    /// Whether all vector components are finite.
    #[must_use]
    pub fn is_finite(&self) -> bool {
        self.position.is_finite() && self.tangent.is_finite() && self.normal.is_finite()
    }
}

impl Field for PathPoint {
    fn put(&self, w: &mut DetWriter) {
        self.position.save(w);
        self.tangent.save(w);
        self.normal.save(w);
    }
    fn get(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let point = Self {
            position: Vec3::load(r)?,
            tangent: Vec3::load(r)?,
            normal: Vec3::load(r)?,
        };
        if point.is_finite() {
            Ok(point)
        } else {
            Err(DetStateError::bad_value("path point is not finite"))
        }
    }
    fn mix(&self, m: &mut Mix) {
        self.position.hash_into(m);
        self.tangent.hash_into(m);
        self.normal.hash_into(m);
    }
}

/// Sampled frame on a [`HermitePath`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PathSample {
    /// Position in path-local space.
    pub position: Vec3,
    /// Unit tangent vector along increasing fraction.
    pub tangent: Vec3,
    /// Unit normal vector perpendicular to `tangent`.
    pub normal: Vec3,
    /// Unit binormal vector `tangent × normal`.
    pub binormal: Vec3,
    /// Parametric derivative magnitude `|dP/dt|` (meters per unit fraction).
    pub speed: f32,
}

/// Piecewise cubic Hermite spline path (Jolt's `PathConstraintPathHermite`).
#[derive(Clone, Debug, PartialEq)]
pub struct HermitePath {
    /// Control points (at least 2).
    pub points: Vec<PathPoint>,
    /// Whether the last control point connects back to point 0.
    pub looped: bool,
}

impl Default for HermitePath {
    fn default() -> Self {
        Self {
            points: vec![
                PathPoint {
                    position: Vec3::ZERO,
                    tangent: Vec3::X,
                    normal: Vec3::Y,
                },
                PathPoint {
                    position: Vec3::X,
                    tangent: Vec3::X,
                    normal: Vec3::Y,
                },
            ],
            looped: false,
        }
    }
}

impl HermitePath {
    /// Validate and construct a Hermite spline path from explicit control points.
    ///
    /// # Errors
    ///
    /// Returns [`JointError::InvalidDef`] if fewer than 2 points are given or any coordinate is non-finite.
    pub fn new(points: Vec<PathPoint>, looped: bool) -> Result<Self, JointError> {
        if points.len() < 2 || points.iter().any(|pt| !pt.is_finite()) {
            return Err(JointError::InvalidDef);
        }
        Ok(Self { points, looped })
    }

    /// Construct a smooth Catmull-Rom Hermite path through `positions` with shared reference `normal`.
    ///
    /// # Errors
    ///
    /// Returns [`JointError::InvalidDef`] if fewer than 2 positions are given or any input is non-finite.
    pub fn from_positions(positions: &[Vec3], normal: Vec3, looped: bool) -> Result<Self, JointError> {
        if positions.len() < 2 || !normal.is_finite() || positions.iter().any(|p| !p.is_finite()) {
            return Err(JointError::InvalidDef);
        }
        let n = positions.len();
        let (_, unit_normal) = normal.length_and_normalize();
        let norm = if unit_normal.length_squared() > TINY_SQ {
            unit_normal
        } else {
            Vec3::Y
        };
        let mut points = Vec::with_capacity(n);
        for i in 0..n {
            let prev = if i == 0 {
                if looped { positions[n - 1] } else { positions[0] }
            } else {
                positions[i - 1]
            };
            let next = if i + 1 == n {
                if looped { positions[0] } else { positions[n - 1] }
            } else {
                positions[i + 1]
            };
            let tangent = if !looped && (i == 0 || i + 1 == n) {
                next - prev
            } else {
                (next - prev).scale(0.5)
            };
            points.push(PathPoint {
                position: positions[i],
                tangent,
                normal: norm,
            });
        }
        Ok(Self { points, looped })
    }

    /// Number of spline segments.
    #[must_use]
    pub fn segment_count(&self) -> usize {
        if self.points.len() < 2 {
            0
        } else if self.looped {
            self.points.len()
        } else {
            self.points.len() - 1
        }
    }

    /// Largest valid path fraction (`segment_count() as f32`).
    #[must_use]
    pub fn max_fraction(&self) -> f32 {
        self.segment_count() as f32
    }

    /// Wrap (if looped) or clamp `t` into `[0, max_fraction()]`.
    #[must_use]
    pub fn normalize_fraction(&self, t: f32) -> f32 {
        let max_t = self.max_fraction();
        if max_t <= 0.0 || !t.is_finite() {
            return 0.0;
        }
        if self.looped {
            let mut r = t % max_t;
            if r < 0.0 {
                r += max_t;
            }
            if r >= max_t { 0.0 } else { r }
        } else {
            det_clamp(t, 0.0, max_t)
        }
    }

    /// Evaluate position and raw derivative `dP/dt` on segment `seg` at local `u` in `[0, 1]`.
    fn eval_segment(&self, seg: usize, u: f32) -> (Vec3, Vec3, Vec3) {
        let n = self.points.len();
        let p0 = self.points[seg % n];
        let p1 = self.points[(seg + 1) % n];
        let u2 = u * u;
        let u3 = u2 * u;

        let h00 = 2.0 * u3 - 3.0 * u2 + 1.0;
        let h10 = u3 - 2.0 * u2 + u;
        let h01 = -2.0 * u3 + 3.0 * u2;
        let h11 = u3 - u2;

        let pos =
            p0.position.scale(h00) + p0.tangent.scale(h10) + p1.position.scale(h01) + p1.tangent.scale(h11);

        let dh00 = 6.0 * u2 - 6.0 * u;
        let dh10 = 3.0 * u2 - 4.0 * u + 1.0;
        let dh01 = -6.0 * u2 + 6.0 * u;
        let dh11 = 3.0 * u2 - 2.0 * u;

        let deriv = p0.position.scale(dh00)
            + p0.tangent.scale(dh10)
            + p1.position.scale(dh01)
            + p1.tangent.scale(dh11);

        let n_interp = Vec3::lerp(p0.normal, p1.normal, u);
        (pos, deriv, n_interp)
    }

    /// Evaluate the path position, orthonormal `(tangent, normal, binormal)` frame and speed at `fraction`.
    #[must_use]
    pub fn evaluate(&self, fraction: f32) -> PathSample {
        let segs = self.segment_count();
        if segs == 0 {
            return PathSample {
                position: Vec3::ZERO,
                tangent: Vec3::X,
                normal: Vec3::Y,
                binormal: Vec3::Z,
                speed: 0.0,
            };
        }
        let t = self.normalize_fraction(fraction);
        let seg = if !self.looped && t >= segs as f32 {
            segs - 1
        } else {
            (t as usize).min(segs - 1)
        };
        let u = det_clamp(t - seg as f32, 0.0, 1.0);
        let (position, deriv, n_interp) = self.eval_segment(seg, u);
        let (speed, mut tangent) = deriv.length_and_normalize();
        if speed <= 1.0e-6 {
            let p0 = self.points[seg % self.points.len()].position;
            let p1 = self.points[(seg + 1) % self.points.len()].position;
            let (chord_len, chord_dir) = (p1 - p0).length_and_normalize();
            tangent = if chord_len > 1.0e-6 { chord_dir } else { Vec3::X };
        }
        let raw_binormal = tangent.cross(n_interp);
        let (b_len, binormal) = raw_binormal.length_and_normalize();
        let binormal = if b_len > 1.0e-6 { binormal } else { tangent.perp() };
        let normal = binormal.cross(tangent).normalize();
        PathSample {
            position,
            tangent,
            normal,
            binormal,
            speed,
        }
    }

    /// Find the fraction `t` on the path closest to path-local `point`, seeded by `hint`.
    #[must_use]
    pub fn closest_point(&self, point: Vec3, hint: f32) -> f32 {
        let segs = self.segment_count();
        if segs == 0 {
            return 0.0;
        }
        let max_t = segs as f32;
        let dist_sq_at = |t: f32| -> f32 {
            let nt = self.normalize_fraction(t);
            let seg = if !self.looped && nt >= max_t {
                segs - 1
            } else {
                (nt as usize).min(segs - 1)
            };
            let u = det_clamp(nt - seg as f32, 0.0, 1.0);
            let (pos, _, _) = self.eval_segment(seg, u);
            (pos - point).length_squared()
        };

        let mut best_t = if hint.is_finite() && hint >= 0.0 {
            self.normalize_fraction(hint)
        } else {
            0.0
        };
        let mut best_d2 = dist_sq_at(best_t);

        // Coarse deterministic scan across all segments so fast jumps never get trapped in a local minimum.
        let step = 1.0 / COARSE_SAMPLES_PER_SEG as f32;
        let total_samples = segs * COARSE_SAMPLES_PER_SEG;
        let end_sample = if self.looped {
            total_samples
        } else {
            total_samples + 1
        };
        for i in 0..end_sample {
            let t = i as f32 * step;
            let d2 = dist_sq_at(t);
            if d2 < best_d2 {
                best_d2 = d2;
                best_t = t;
            }
        }

        // Golden-section local refinement on `[best_t - step, best_t + step]`.
        let mut lo = best_t - step;
        let mut hi = best_t + step;
        if !self.looped {
            lo = det_clamp(lo, 0.0, max_t);
            hi = det_clamp(hi, 0.0, max_t);
        }
        // Golden ratio conjugate `(sqrt(5) - 1) / 2`.
        let inv_phi = 0.5 * (sqrt(5.0) - 1.0);
        let mut c = hi - inv_phi * (hi - lo);
        let mut d = lo + inv_phi * (hi - lo);
        let mut fc = dist_sq_at(c);
        let mut fd = dist_sq_at(d);
        for _ in 0..REFINE_ITERS {
            if fc < fd {
                hi = d;
                d = c;
                fd = fc;
                c = hi - inv_phi * (hi - lo);
                fc = dist_sq_at(c);
            } else {
                lo = c;
                c = d;
                fc = fd;
                d = lo + inv_phi * (hi - lo);
                fd = dist_sq_at(d);
            }
        }
        let mid = 0.5 * (lo + hi);
        let fmid = dist_sq_at(mid);
        let final_t = if fmid < best_d2 { mid } else { best_t };
        self.normalize_fraction(final_t)
    }

    /// Approximate arc length of the entire path by polyline sampling.
    #[must_use]
    pub fn approx_length(&self, samples_per_segment: usize) -> f32 {
        let segs = self.segment_count();
        let steps = samples_per_segment.max(1);
        if segs == 0 {
            return 0.0;
        }
        let mut total = 0.0f32;
        let mut prev = self.evaluate(0.0).position;
        let count = segs * steps;
        for i in 1..=count {
            let t = i as f32 / steps as f32;
            let cur = self.evaluate(t).position;
            total += (cur - prev).length();
            prev = cur;
        }
        total
    }
}

impl Field for HermitePath {
    fn put(&self, w: &mut DetWriter) {
        w.bool(self.looped);
        w.seq(&self.points, |w, pt| pt.put(w));
    }
    fn get(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let looped = r.bool()?;
        let points = r.seq(PathPoint::get)?;
        if points.len() < 2 {
            return Err(DetStateError::bad_value("hermite path needs >= 2 points"));
        }
        Ok(Self { points, looped })
    }
    fn mix(&self, m: &mut Mix) {
        m.u64(u64::from(self.looped));
        m.u64(self.points.len() as u64);
        for pt in &self.points {
            pt.mix(m);
        }
    }
}

/// How body B's rotation is constrained relative to the path (Jolt's `EPathRotationConstraintType`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PathRotationConstraintType {
    /// Body B rotates freely.
    #[default]
    Free,
    /// Body B may only rotate around the path tangent.
    ConstrainAroundTangent,
    /// Body B may only rotate around the path normal.
    ConstrainAroundNormal,
    /// Body B may only rotate around the path binormal.
    ConstrainAroundBinormal,
    /// Body B's orientation is locked to the path's `(tangent, normal, binormal)` frame.
    ConstrainToPath,
    /// Body B's orientation is locked to body A's frame (ignoring path curvature).
    FullyConstrained,
}

impl Field for PathRotationConstraintType {
    fn put(&self, w: &mut DetWriter) {
        let tag = match self {
            Self::Free => 0u8,
            Self::ConstrainAroundTangent => 1,
            Self::ConstrainAroundNormal => 2,
            Self::ConstrainAroundBinormal => 3,
            Self::ConstrainToPath => 4,
            Self::FullyConstrained => 5,
        };
        w.u8(tag);
    }
    fn get(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        match r.u8()? {
            0 => Ok(Self::Free),
            1 => Ok(Self::ConstrainAroundTangent),
            2 => Ok(Self::ConstrainAroundNormal),
            3 => Ok(Self::ConstrainAroundBinormal),
            4 => Ok(Self::ConstrainToPath),
            5 => Ok(Self::FullyConstrained),
            t => Err(DetStateError::bad_value(format_args!(
                "path rotation constraint tag {t}"
            ))),
        }
    }
    fn mix(&self, m: &mut Mix) {
        let tag = match self {
            Self::Free => 0u64,
            Self::ConstrainAroundTangent => 1,
            Self::ConstrainAroundNormal => 2,
            Self::ConstrainAroundBinormal => 3,
            Self::ConstrainToPath => 4,
            Self::FullyConstrained => 5,
        };
        m.u64(tag);
    }
}

/// A path joint definition (Jolt's `PathConstraintSettings`).
#[derive(Clone, Debug, PartialEq)]
pub struct PathJointDef {
    /// Shared joint settings (`local_frame_a` places the path on body A; `local_frame_b` is the follower frame on body B).
    pub base: JointDef,
    /// Piecewise cubic Hermite spline path in `local_frame_a` space.
    pub path: HermitePath,
    /// Initial path fraction (negative snaps to closest point on first prepare).
    pub path_fraction: f32,
    /// Passive friction force along the path tangent when the motor is off (N, `>= 0`).
    pub max_friction_force: f32,
    /// Motor spring and force limits along the path tangent.
    pub motor_settings: MotorSettings,
    /// Motor mode along the path tangent.
    pub motor_state: MotorState,
    /// Target speed along the path tangent (m/s) in `Velocity` or `PositionAndVelocity` mode.
    pub target_velocity: f32,
    /// Target path fraction in `Position` or `PositionAndVelocity` mode.
    pub target_path_fraction: f32,
    /// How body B's orientation is constrained to the path.
    pub rotation_constraint: PathRotationConstraintType,
}

impl Default for PathJointDef {
    fn default() -> Self {
        Self {
            base: JointDef::default(),
            path: HermitePath::default(),
            path_fraction: -1.0,
            max_friction_force: 0.0,
            motor_settings: MotorSettings::default(),
            motor_state: MotorState::Off,
            target_velocity: 0.0,
            target_path_fraction: 0.0,
            rotation_constraint: PathRotationConstraintType::Free,
        }
    }
}

/// The path joint's spline, motor settings, live fraction and constraint parts.
#[derive(Clone, Debug, Default)]
pub(crate) struct PathJoint {
    pub path: HermitePath,
    pub path_fraction: f32,
    pub fraction_initialized: bool,
    pub max_friction_force: f32,
    pub motor_settings: MotorSettings,
    pub motor_state: MotorState,
    pub target_velocity: f32,
    pub target_path_fraction: f32,
    pub rotation_constraint: PathRotationConstraintType,
    pub trans_normal: AxisPart,
    pub trans_binormal: AxisPart,
    pub limit_min: AxisPart,
    pub limit_max: AxisPart,
    pub motor: AxisPart,
    pub rot_euler: RotationEulerPart,
    pub rot_angle_0: AnglePart,
    pub rot_angle_1: AnglePart,
    /// Last substep's world frame `(tangent, normal, binormal)` for reaction reporting.
    pub last_tangent: Vec3,
    pub last_normal: Vec3,
    pub last_binormal: Vec3,
    /// Last substep's locked angular axes for 2-DOF rotation constraint torque reporting.
    pub last_rot_axis_0: Vec3,
    pub last_rot_axis_1: Vec3,
}

saved_fields!(PathJoint {
    path,
    path_fraction,
    fraction_initialized,
    max_friction_force,
    motor_settings,
    motor_state,
    target_velocity,
    target_path_fraction,
    rotation_constraint,
    trans_normal,
    trans_binormal,
    limit_min,
    limit_max,
    motor,
    rot_euler,
    rot_angle_0,
    rot_angle_1,
    last_tangent,
    last_normal,
    last_binormal,
    last_rot_axis_0,
    last_rot_axis_1,
});

impl PathJoint {
    /// Validate and construct from [`PathJointDef`].
    pub(crate) fn from_def(def: &PathJointDef) -> Result<Self, JointError> {
        if def.path.points.len() < 2
            || def.path.points.iter().any(|pt| !pt.is_finite())
            || !def.path_fraction.is_finite()
            || !def.max_friction_force.is_finite()
            || def.max_friction_force < 0.0
            || !def.motor_settings.is_valid()
            || !def.target_velocity.is_finite()
            || !def.target_path_fraction.is_finite()
        {
            return Err(JointError::InvalidDef);
        }
        let fraction_initialized = def.path_fraction >= 0.0;
        let path_fraction = if fraction_initialized {
            def.path.normalize_fraction(def.path_fraction)
        } else {
            0.0
        };
        Ok(Self {
            path: def.path.clone(),
            path_fraction,
            fraction_initialized,
            max_friction_force: def.max_friction_force,
            motor_settings: def.motor_settings,
            motor_state: def.motor_state,
            target_velocity: def.target_velocity,
            target_path_fraction: def.path.normalize_fraction(def.target_path_fraction),
            rotation_constraint: def.rotation_constraint,
            trans_normal: AxisPart::default(),
            trans_binormal: AxisPart::default(),
            limit_min: AxisPart::default(),
            limit_max: AxisPart::default(),
            motor: AxisPart::default(),
            rot_euler: RotationEulerPart::default(),
            rot_angle_0: AnglePart::default(),
            rot_angle_1: AnglePart::default(),
            last_tangent: Vec3::X,
            last_normal: Vec3::Y,
            last_binormal: Vec3::Z,
            last_rot_axis_0: Vec3::Y,
            last_rot_axis_1: Vec3::Z,
        })
    }

    /// Update motor configuration without rebuilding the joint.
    pub(crate) fn update_motor(
        &mut self,
        state: MotorState,
        settings: MotorSettings,
        target_velocity: f32,
        target_path_fraction: f32,
        max_friction_force: f32,
    ) -> Result<(), JointError> {
        if !settings.is_valid()
            || !target_velocity.is_finite()
            || !target_path_fraction.is_finite()
            || !max_friction_force.is_finite()
            || max_friction_force < 0.0
        {
            return Err(JointError::InvalidDef);
        }
        if self.motor_state != state {
            self.motor.reset();
        }
        self.motor_state = state;
        self.motor_settings = settings;
        self.target_velocity = target_velocity;
        self.target_path_fraction = self.path.normalize_fraction(target_path_fraction);
        self.max_friction_force = max_friction_force;
        Ok(())
    }

    pub(crate) fn prepare(&mut self, p: &Prep, ctx: &JointContext<'_>) {
        if !self.fraction_initialized {
            let p_a_origin = p.center_a + p.frame_a.p;
            let p_b_anchor = p.center_b + p.frame_b.p;
            let p_b_local = p.frame_a.q.inv_rotate(p_b_anchor - p_a_origin);
            self.path_fraction = self.path.closest_point(p_b_local, -1.0);
            self.fraction_initialized = true;
        }
        if !ctx.enable_warm_starting {
            self.reset_warm_start();
        } else if p.fixed_rotation {
            self.rot_euler.reset();
            self.rot_angle_0.reset();
            self.rot_angle_1.reset();
        }
    }

    pub(crate) fn warm_start(&mut self, p: &Prep, a: &mut BodyState, b: &mut BodyState) {
        let sp = substep_prep(p, a, b);
        let q_a = a.dq.mul_quat(sp.frame_a.q);
        let r_b = b.dq.rotate(sp.frame_b.p);
        let p_b_anchor = sp.center_b + b.dp + r_b;
        let r1_plus_u = p_b_anchor - (sp.center_a + a.dp);

        let sample = self.path.evaluate(self.path_fraction);
        let t_w = q_a.rotate(sample.tangent);
        let n_w = q_a.rotate(sample.normal);
        let b_w = q_a.rotate(sample.binormal);

        self.trans_normal.warm_start(
            &sp,
            a,
            b,
            AxisGeom {
                r1_plus_u,
                r_b,
                axis: n_w,
            },
        );
        self.trans_binormal.warm_start(
            &sp,
            a,
            b,
            AxisGeom {
                r1_plus_u,
                r_b,
                axis: b_w,
            },
        );
        if !self.path.looped {
            self.limit_min.warm_start(
                &sp,
                a,
                b,
                AxisGeom {
                    r1_plus_u,
                    r_b,
                    axis: t_w,
                },
            );
            self.limit_max.warm_start(
                &sp,
                a,
                b,
                AxisGeom {
                    r1_plus_u,
                    r_b,
                    axis: -t_w,
                },
            );
        }
        self.motor.warm_start(
            &sp,
            a,
            b,
            AxisGeom {
                r1_plus_u,
                r_b,
                axis: t_w,
            },
        );
        if !sp.fixed_rotation {
            match self.rotation_constraint {
                PathRotationConstraintType::Free => {}
                PathRotationConstraintType::ConstrainToPath
                | PathRotationConstraintType::FullyConstrained => {
                    self.rot_euler.warm_start(&sp, a, b);
                }
                PathRotationConstraintType::ConstrainAroundTangent
                | PathRotationConstraintType::ConstrainAroundNormal
                | PathRotationConstraintType::ConstrainAroundBinormal => {
                    self.rot_angle_0.warm_start(&sp, a, b, self.last_rot_axis_0);
                    self.rot_angle_1.warm_start(&sp, a, b, self.last_rot_axis_1);
                }
            }
        }
    }

    pub(crate) fn solve(
        &mut self,
        p: &Prep,
        a: &mut BodyState,
        b: &mut BodyState,
        ctx: &JointContext<'_>,
        use_bias: bool,
    ) {
        let sp = substep_prep(p, a, b);
        let q_a = a.dq.mul_quat(sp.frame_a.q);
        let p_a_origin = sp.center_a + a.dp + a.dq.rotate(sp.frame_a.p);
        let r_b = b.dq.rotate(sp.frame_b.p);
        let p_b_anchor = sp.center_b + b.dp + r_b;
        let p_b_local = q_a.inv_rotate(p_b_anchor - p_a_origin);

        self.path_fraction = self.path.closest_point(p_b_local, self.path_fraction);
        let sample = self.path.evaluate(self.path_fraction);
        let p_path_world = p_a_origin + q_a.rotate(sample.position);
        let t_w = q_a.rotate(sample.tangent);
        let n_w = q_a.rotate(sample.normal);
        let b_w = q_a.rotate(sample.binormal);
        self.last_tangent = t_w;
        self.last_normal = n_w;
        self.last_binormal = b_w;

        let sep = p_b_anchor - p_path_world;
        let r1_plus_u = p_b_anchor - (sp.center_a + a.dp);

        self.trans_normal.solve_locked(
            &sp,
            a,
            b,
            AxisGeom {
                r1_plus_u,
                r_b,
                axis: n_w,
            },
            sep.dot(n_w),
            use_bias,
        );
        self.trans_binormal.solve_locked(
            &sp,
            a,
            b,
            AxisGeom {
                r1_plus_u,
                r_b,
                axis: b_w,
            },
            sep.dot(b_w),
            use_bias,
        );

        if !self.path.looped {
            let max_f = self.path.max_fraction();
            if self.path_fraction <= 1.0e-4 {
                self.limit_min.solve_limit(
                    &sp,
                    (a, b),
                    AxisGeom {
                        r1_plus_u,
                        r_b,
                        axis: t_w,
                    },
                    (sep.dot(t_w), SpringSettings::default()),
                    ctx,
                    use_bias,
                );
            } else {
                self.limit_min.reset();
            }
            if self.path_fraction >= max_f - 1.0e-4 {
                self.limit_max.solve_limit(
                    &sp,
                    (a, b),
                    AxisGeom {
                        r1_plus_u,
                        r_b,
                        axis: -t_w,
                    },
                    (-sep.dot(t_w), SpringSettings::default()),
                    ctx,
                    use_bias,
                );
            } else {
                self.limit_max.reset();
            }
        } else {
            self.limit_min.reset();
            self.limit_max.reset();
        }

        if use_bias {
            if self.motor_state != MotorState::Off || self.max_friction_force > 0.0 {
                let mut df = self.path_fraction - self.target_path_fraction;
                if self.path.looped {
                    let max_f = self.path.max_fraction();
                    let half = 0.5 * max_f;
                    if df > half {
                        df -= max_f;
                    } else if df < -half {
                        df += max_f;
                    }
                }
                let pos_error = df * sample.speed + sep.dot(t_w);
                self.motor.solve_motor(
                    &sp,
                    (a, b),
                    AxisGeom {
                        r1_plus_u,
                        r_b,
                        axis: t_w,
                    },
                    MotorRow {
                        state: self.motor_state,
                        pos_error,
                        target_velocity: self.target_velocity,
                        settings: &self.motor_settings,
                        max_friction: self.max_friction_force,
                    },
                    ctx.h,
                );
            } else {
                self.motor.reset();
            }
        }

        if !sp.fixed_rotation {
            let q_b = b.dq.mul_quat(sp.frame_b.q);
            match self.rotation_constraint {
                PathRotationConstraintType::Free => {}
                PathRotationConstraintType::FullyConstrained => {
                    self.rot_euler
                        .solve(&sp, a, b, (q_a, q_b), Quaternion::IDENTITY, use_bias);
                }
                PathRotationConstraintType::ConstrainToPath => {
                    let q_path =
                        q_a.mul_quat(quat_from_basis(sample.tangent, sample.normal, sample.binormal));
                    self.rot_euler
                        .solve(&sp, a, b, (q_path, q_b), Quaternion::IDENTITY, use_bias);
                }
                PathRotationConstraintType::ConstrainAroundTangent
                | PathRotationConstraintType::ConstrainAroundNormal
                | PathRotationConstraintType::ConstrainAroundBinormal => {
                    let (u_path, u_b, e1, e2) = match self.rotation_constraint {
                        PathRotationConstraintType::ConstrainAroundTangent => {
                            (t_w, q_b.rotate(Vec3::X), n_w, b_w)
                        }
                        PathRotationConstraintType::ConstrainAroundNormal => {
                            (n_w, q_b.rotate(Vec3::Y), b_w, t_w)
                        }
                        _ => (b_w, q_b.rotate(Vec3::Z), t_w, n_w),
                    };
                    self.last_rot_axis_0 = e1;
                    self.last_rot_axis_1 = e2;
                    let cross = u_path.cross(u_b);
                    let sin_a = cross.length();
                    let cos_a = u_path.dot(u_b);
                    let theta = DetMath::atan2(ctx.math, sin_a, cos_a);
                    let err = if sin_a > 1.0e-6 {
                        cross.scale(theta / sin_a)
                    } else if cos_a < 0.0 {
                        e1.scale(PI)
                    } else {
                        cross
                    };
                    self.rot_angle_0
                        .solve_locked(&sp, a, b, e1, err.dot(e1), use_bias);
                    self.rot_angle_1
                        .solve_locked(&sp, a, b, e2, err.dot(e2), use_bias);
                }
            }
        }
    }

    /// World-space linear impulse vector applied along the path frame (`N*s`).
    pub(crate) fn linear_impulse_vec(&self) -> Vec3 {
        let mut imp = self.last_normal.scale(self.trans_normal.total_lambda);
        imp = mul_add(imp, self.trans_binormal.total_lambda, self.last_binormal);
        let axial = self.limit_min.total_lambda - self.limit_max.total_lambda + self.motor.total_lambda;
        mul_add(imp, axial, self.last_tangent)
    }

    /// Linear impulse magnitude (`N*s`).
    pub(crate) fn linear_impulse(&self) -> f32 {
        self.linear_impulse_vec().length()
    }

    /// World-space constraint torque (`N*m`).
    pub(crate) fn torque(&self, inv_h: f32) -> Vec3 {
        let ang = match self.rotation_constraint {
            PathRotationConstraintType::Free => Vec3::ZERO,
            PathRotationConstraintType::ConstrainToPath | PathRotationConstraintType::FullyConstrained => {
                self.rot_euler.total_lambda
            }
            PathRotationConstraintType::ConstrainAroundTangent
            | PathRotationConstraintType::ConstrainAroundNormal
            | PathRotationConstraintType::ConstrainAroundBinormal => {
                let v = self.last_rot_axis_0.scale(self.rot_angle_0.total_lambda);
                mul_add(v, self.rot_angle_1.total_lambda, self.last_rot_axis_1)
            }
        };
        ang.scale(inv_h)
    }

    /// Zero all warm-start impulses.
    pub(crate) fn reset_warm_start(&mut self) {
        self.trans_normal.reset();
        self.trans_binormal.reset();
        self.limit_min.reset();
        self.limit_max.reset();
        self.motor.reset();
        self.rot_euler.reset();
        self.rot_angle_0.reset();
        self.rot_angle_1.reset();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::DetReadLimits;

    #[test]
    fn a_saved_path_point_that_is_not_finite_is_refused() {
        let load = |x: f32| {
            let point = PathPoint {
                position: Vec3::new(x, 0.0, 0.0),
                tangent: Vec3::X,
                normal: Vec3::Y,
            };
            let mut w = DetWriter::new();
            point.put(&mut w);
            let bytes = w.into_bytes().expect("write");
            let mut r = DetReader::new(&bytes, DetReadLimits::default()).expect("reader");
            PathPoint::get(&mut r)
        };
        assert!(load(1.0).is_ok());
        assert!(load(f32::NAN).is_err());
        assert!(load(f32::INFINITY).is_err());
    }
}
