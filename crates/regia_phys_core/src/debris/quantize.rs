// SPDX-License-Identifier: MPL-2.0
//! Quantize-on-store rule for rigid debris (ADR-14320).
//!
//! Applies to the rigid tier (`ChunkCollide::Full`) only. After each Soft Step tick, each awake
//! rigid chunk's pose and velocity are rounded onto a configurable integer grid (for example
//! millimeters, milliradians, and Q10 velocity per tick), reconstructed from those exact integers,
//! and written back into the solver [`crate::world::World`]. The next step reads the quantized
//! state, and [`QuantizedRigidPose`] is stored and hashed with the chunk record.
//!
//! This is a quantize-on-store rule, not a second integrator. Bodies that are already asleep in
//! the solver world are left untouched (their stored pose is already on the grid from the step
//! they went to sleep), and writing a quantized awake pose preserves `sleep_time` so a resting
//! pile settles and stays asleep.

use crate::constants::PI;
use crate::det_math::DetMath;
use crate::float::det_min;
use crate::hash::{Mix, StateHash};
use crate::linalg::{Quaternion, Transform, Vec3};
use crate::state::{DetReader, DetState, DetStateError, DetWriter};

/// Largest `f32` strictly below `i32::MAX as f32` (exact integer `2_147_483_520`).
const MAX_I32_F32: f32 = 2_147_483_520.0;
/// Exact `i32::MIN as f32` (`-2_147_483_648.0`).
const MIN_I32_F32: f32 = -2_147_483_648.0;

/// Grid resolution parameters for quantize-on-store rigid debris.
///
/// Every unit is in SI base units per grid step (positive finite):
/// - `position_unit`: meters per integer step (e.g. `0.001` = 1 mm);
/// - `angle_unit`: radians per integer step of the exponential-map rotation vector (e.g. `0.001` = 1 mrad);
/// - `linear_vel_unit`: m/s per integer step (e.g. Q10 mm/tick at 60 Hz = `0.001 * 60.0 / 1024.0`);
/// - `angular_vel_unit`: rad/s per integer step (e.g. Q10 mrad/tick at 60 Hz = `0.001 * 60.0 / 1024.0`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct QuantizeGrid {
    /// Meters per position grid step.
    pub position_unit: f32,
    /// Radians per rotation-vector grid step.
    pub angle_unit: f32,
    /// Meters per second per linear velocity grid step.
    pub linear_vel_unit: f32,
    /// Radians per second per angular velocity grid step.
    pub angular_vel_unit: f32,
}

impl QuantizeGrid {
    /// Millimeters (`1e-3 m`), milliradians (`1e-3 rad`), and Q10 (`1/1024` mm/tick and mrad/tick)
    /// at `tick_hz` ticks per second.
    #[must_use]
    pub fn mm_mrad_q10(tick_hz: f32) -> Self {
        let hz = if tick_hz.is_finite() && tick_hz > 0.0 {
            tick_hz
        } else {
            60.0
        };
        let q10_unit = 0.001 * hz / 1024.0;
        Self {
            position_unit: 0.001,
            angle_unit: 0.001,
            linear_vel_unit: q10_unit,
            angular_vel_unit: q10_unit,
        }
    }

    /// Returns `true` when all four grid units are finite and strictly positive.
    #[must_use]
    pub fn is_valid(self) -> bool {
        self.position_unit.is_finite()
            && self.position_unit > 0.0
            && self.angle_unit.is_finite()
            && self.angle_unit > 0.0
            && self.linear_vel_unit.is_finite()
            && self.linear_vel_unit > 0.0
            && self.angular_vel_unit.is_finite()
            && self.angular_vel_unit > 0.0
    }

    pub(crate) fn save(&self, w: &mut DetWriter) {
        w.f32(self.position_unit);
        w.f32(self.angle_unit);
        w.f32(self.linear_vel_unit);
        w.f32(self.angular_vel_unit);
    }

    pub(crate) fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            position_unit: r.f32()?,
            angle_unit: r.f32()?,
            linear_vel_unit: r.f32()?,
            angular_vel_unit: r.f32()?,
        })
    }
}

impl Default for QuantizeGrid {
    /// 1 mm, 1 mrad, Q10 velocity per tick at 60 Hz.
    fn default() -> Self {
        Self::mm_mrad_q10(60.0)
    }
}

impl StateHash for QuantizeGrid {
    fn hash_into(&self, mix: &mut Mix) {
        mix.f32(self.position_unit);
        mix.f32(self.angle_unit);
        mix.f32(self.linear_vel_unit);
        mix.f32(self.angular_vel_unit);
    }
}

/// Integer grid state of one rigid chunk after quantize-on-store.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QuantizedRigidPose {
    /// Position in [`QuantizeGrid::position_unit`] steps.
    pub pos: [i32; 3],
    /// Exponential-map rotation vector (`axis * angle`) in [`QuantizeGrid::angle_unit`] steps.
    pub rot: [i32; 3],
    /// Linear velocity in [`QuantizeGrid::linear_vel_unit`] steps.
    pub lin_vel: [i32; 3],
    /// Angular velocity in [`QuantizeGrid::angular_vel_unit`] steps.
    pub ang_vel: [i32; 3],
}

impl StateHash for QuantizedRigidPose {
    fn hash_into(&self, mix: &mut Mix) {
        self.pos.hash_into(mix);
        self.rot.hash_into(mix);
        self.lin_vel.hash_into(mix);
        self.ang_vel.hash_into(mix);
    }
}

impl DetState for QuantizedRigidPose {
    const STATE_TAG: [u8; 8] = *b"debqpose";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        for v in self.pos {
            w.i32(v);
        }
        for v in self.rot {
            w.i32(v);
        }
        for v in self.lin_vel {
            w.i32(v);
        }
        for v in self.ang_vel {
            w.i32(v);
        }
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            pos: [r.i32()?, r.i32()?, r.i32()?],
            rot: [r.i32()?, r.i32()?, r.i32()?],
            lin_vel: [r.i32()?, r.i32()?, r.i32()?],
            ang_vel: [r.i32()?, r.i32()?, r.i32()?],
        })
    }
}

/// Round `value / unit` half away from zero to `i32` (saturating, `-0.0` and non-finite -> `0`).
///
/// Exact operation order:
/// 1. `scaled = value / unit` (one IEEE division).
/// 2. Saturate to `[MIN_I32_F32, MAX_I32_F32]`.
/// 3. `scaled.round() as i32` (half away from zero).
#[inline]
#[must_use]
pub fn round_to_grid(value: f32, unit: f32) -> i32 {
    if !value.is_finite() || !unit.is_finite() || unit <= 0.0 || value == 0.0 {
        return 0;
    }
    let scaled = value / unit;
    if !scaled.is_finite() {
        return if scaled.is_sign_negative() {
            i32::MIN
        } else {
            i32::MAX
        };
    }
    if scaled >= MAX_I32_F32 {
        return i32::MAX;
    }
    if scaled <= MIN_I32_F32 {
        return i32::MIN;
    }
    scaled.round() as i32
}

/// Reconstruct `f32` from an integer grid value and positive finite `unit`, folding zero to
/// `+0.0`. Invalid units return zero; overflow saturates to the finite `f32` bounds.
#[inline]
#[must_use]
pub fn from_grid(v: i32, unit: f32) -> f32 {
    if v == 0 || !unit.is_finite() || unit <= 0.0 {
        return 0.0;
    }
    let value = v as f32 * unit;
    if value.is_infinite() {
        if value.is_sign_negative() {
            f32::MIN
        } else {
            f32::MAX
        }
    } else {
        value
    }
}

/// Round a 3-vector onto `unit`, returning both the integer grid coordinates and the reconstructed
/// `f32` vector.
#[must_use]
pub fn quantize_vec3(v: Vec3, unit: f32) -> ([i32; 3], Vec3) {
    let i = [
        round_to_grid(v.x, unit),
        round_to_grid(v.y, unit),
        round_to_grid(v.z, unit),
    ];
    let f = Vec3::new(
        from_grid(i[0], unit),
        from_grid(i[1], unit),
        from_grid(i[2], unit),
    );
    (i, f)
}

/// Round a quaternion onto `angle_unit` via its canonical exponential-map rotation vector
/// (`axis * angle`, `angle` in `[0, pi]`), returning the integer vector and reconstructed unit
/// quaternion.
///
/// Re-quantizing the returned quaternion reproduces the exact same integer vector (idempotent).
/// Rounding cycles select their lexicographically smallest integer vector. A provider that does
/// not reach a cycle in 4096 cycle-finding steps returns identity, bounding work for incompatible
/// math. Cycle finding uses constant space.
#[must_use]
pub fn quantize_quaternion<M: DetMath>(q: Quaternion, angle_unit: f32, math: &M) -> ([i32; 3], Quaternion) {
    let first = quantize_quaternion_once(q, angle_unit, math);
    let mut slow = quantize_quaternion_once(first.1, angle_unit, math);
    if first.0 == slow.0 {
        return first;
    }
    let mut fast = quantize_quaternion_once(slow.1, angle_unit, math);
    for _ in 0..4096 {
        if slow.0 == fast.0 {
            let mut canonical = slow;
            let mut cursor = quantize_quaternion_once(slow.1, angle_unit, math);
            for _ in 0..4096 {
                if cursor.0 == slow.0 {
                    return canonical;
                }
                if cursor.0 < canonical.0 {
                    canonical = cursor;
                }
                cursor = quantize_quaternion_once(cursor.1, angle_unit, math);
            }
            break;
        }
        slow = quantize_quaternion_once(slow.1, angle_unit, math);
        fast = quantize_quaternion_once(
            quantize_quaternion_once(fast.1, angle_unit, math).1,
            angle_unit,
            math,
        );
    }
    // Bound work for providers whose exponential/logarithm pair does not define a stable grid.
    ([0; 3], Quaternion::IDENTITY)
}

fn quantize_quaternion_once<M: DetMath>(q: Quaternion, angle_unit: f32, math: &M) -> ([i32; 3], Quaternion) {
    let mut qn = q.normalize();
    if qn.s < 0.0 {
        qn = Quaternion::new(-qn.v, -qn.s);
    }
    let v_len = qn.v.length();
    if v_len <= 1.0e-7 {
        return ([0, 0, 0], Quaternion::IDENTITY);
    }
    let angle = 2.0 * DetMath::atan2(math, v_len, qn.s);
    let rv = qn.v.scale(angle / v_len);
    let (mut rot_i, mut rq) = quantize_vec3(rv, angle_unit);
    let mut theta = rq.length();
    if theta <= 1.0e-7 {
        return ([0, 0, 0], Quaternion::IDENTITY);
    }
    // Keep the quantized rotation vector within the principal ball (theta <= pi) so the
    // reconstructed quaternion always has s >= 0 and re-quantizes to the exact same integer grid.
    if theta >= PI {
        // The f32 PI lies just above real pi. Keep several representable steps below it
        // so component rounding cannot reconstruct a negative quaternion scalar at the seam.
        let below_pi = f32::from_bits(PI.to_bits() - 4);
        let clamped_angle = det_min(PI - angle_unit, below_pi);
        let clamped_rv = if clamped_angle > 0.0 {
            rq.scale(clamped_angle / theta)
        } else {
            Vec3::ZERO
        };
        let (ci, cq) = quantize_vec3(clamped_rv, angle_unit);
        rot_i = ci;
        rq = cq;
        theta = rq.length();
        if theta <= 1.0e-7 {
            return ([0, 0, 0], Quaternion::IDENTITY);
        }
    }
    let (s, c) = DetMath::sin_cos(math, 0.5 * theta);
    let out = Quaternion::new(rq.scale(s / theta), c).normalize();
    (rot_i, out)
}

/// Apply the quantize-on-store rule to a rigid chunk's pose and velocities.
#[must_use]
pub fn quantize_rigid_state<M: DetMath>(
    pose: Transform,
    linear_velocity: Vec3,
    angular_velocity: Vec3,
    grid: &QuantizeGrid,
    math: &M,
) -> (QuantizedRigidPose, Transform, Vec3, Vec3) {
    let (pos, p_q) = quantize_vec3(pose.p, grid.position_unit);
    let (rot, q_q) = quantize_quaternion(pose.q, grid.angle_unit, math);
    let (lin_vel, v_q) = quantize_vec3(linear_velocity, grid.linear_vel_unit);
    let (ang_vel, w_q) = quantize_vec3(angular_velocity, grid.angular_vel_unit);
    (
        QuantizedRigidPose {
            pos,
            rot,
            lin_vel,
            ang_vel,
        },
        Transform::new(p_q, q_q),
        v_q,
        w_q,
    )
}
