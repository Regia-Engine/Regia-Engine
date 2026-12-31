// SPDX-License-Identifier: MPL-2.0
//! CPU oracle matching the documented `f32` operation order of the GPU integrate and sleep shaders
//! (spec 146 § 4 items 1 and 5).
//!
//! # Integrate operation order
//!
//! Both [`integrate_body_oracle`] and `integrate.wgsl` execute the following `f32` sequence for
//! each dynamic, awake (or waking) slot, matching `regia_phys_core::solver` (`integrate_velocities`
//! then `integrate_positions_range`, followed by the `World::finalize_body` pose write):
//!
//! 1. **Skip check.** If `body_type != 0` (kinematic) or `inv_mass <= 0.0`, return without moving
//!    the body. If `(sleep_state & 1) != 0` and `(sleep_state & 6) == 0`, return without moving.
//! 2. **Damping factors.**
//!    - `linear_damping = if linear_damping_rate == 0.0 { 1.0 } else { 1.0 / (1.0 + h * linear_damping_rate) }`
//!    - `angular_damping = if angular_damping_rate == 0.0 { 1.0 } else { 1.0 / (1.0 + h * angular_damping_rate) }`
//! 3. **Linear velocity update (`Vec3::blend2`, then `mul_add`).**
//!    - `s_f = h * inv_mass`, `s_g = h * gravity_scale`
//!    - `dv = [s_f * force[k] + s_g * gravity[k]]`
//!    - Mask locked linear axes of `dv` to `0.0`.
//!    - `v[k] = dv[k] + linear_damping * v[k]`
//! 4. **Angular velocity update (body frame).**
//!    - `torque_body = quat_inv_rotate(q, torque_world)`
//!    - `dw[k] = h * (inv_inertia_body[k] * torque_body[k])`
//!    - `w[k] = dw[k] + angular_damping * w[k]`
//!    - Mask locked linear/angular axes of `v` and `w` to `0.0`.
//! 5. **Speed clamps.**
//!    - `v2 = v.x*v.x + v.y*v.y + v.z*v.z`; if `v2 > max_linear_speed * max_linear_speed`, scale
//!      `v` by `max_linear_speed / sqrt(v2)`.
//!    - `max_angular_speed = (0.25 * PI) * inv_dt`; `w2 = w.x*w.x + w.y*w.y + w.z*w.z`; if
//!      `w2 > max_angular_speed * max_angular_speed` and `!allow_fast_rotation`, scale `w` by
//!      `max_angular_speed / sqrt(w2)`.
//! 6. **Position and orientation advance.**
//!    - `pos[k] = pos[k] + h * v[k]`
//!    - `w_world = quat_rotate(q, w)`
//!    - `dr = [h * w_world[k]]`
//!    - `dq = quat_normalize([0.5 * dr.x, 0.5 * dr.y, 0.5 * dr.z, 1.0])`
//!    - `q = quat_normalize(quat_mul(dq, q))`
//!
//! # Vendor FMA / `sqrt` ULP bound
//!
//! GPU shader compilers may contract `a + s * b` into a fused multiply-add (`fma`) or evaluate
//! `1.0 / sqrt(x)` within WGSL's precision rules, which can shift an `f32` component by a few ULPs
//! relative to unfused CPU arithmetic. [`MAX_INTEGRATE_ULP`] bounds the maximum permitted ULP
//! difference per component on a single integrate tick and is checked on the device under test.

use regia_phys_core::constants::{MAX_ROTATION, PI};
use regia_phys_core::linalg::TINY_SQ;

use crate::layout::{
    BODY_TYPE_DYNAMIC, EXTRA_FLAG_ALLOW_FAST_ROTATION, EXTRA_FLAG_MOTION_LOCKS_SHIFT,
    SLEEP_FLAG_WAKE_KINEMATIC, SLEEP_FLAG_WAKE_NEIGHBOR, SLEEP_STATE_ASLEEP, SLEEP_STATE_AWAKE,
};

/// Maximum allowed ULP difference per `f32` component between [`integrate_body_oracle`] and a GPU
/// device's single-step integrate readback (allows hardware FMA contraction and WGSL `sqrt`
/// rounding without hiding integration bugs).
pub const MAX_INTEGRATE_ULP: u32 = 4;

/// Per-body input for one substep of [`integrate_body_oracle`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct IntegrateBodyInput {
    /// Center-of-mass world position `[x, y, z]`.
    pub position: [f32; 3],
    /// Unit orientation quaternion `[x, y, z, w]` (body to world).
    pub orientation: [f32; 4],
    /// Linear velocity `[vx, vy, vz]` (m/s).
    pub linear_velocity: [f32; 3],
    /// Angular velocity `[wx, wy, wz]` in body frame (rad/s).
    pub angular_velocity: [f32; 3],
    /// Inverse mass (0 for kinematic).
    pub inv_mass: f32,
    /// Diagonal body-frame inverse inertia `[inv_ixx, inv_iyy, inv_izz]`.
    pub inv_inertia_body: [f32; 3],
    /// Body type (`0` dynamic, `1` kinematic).
    pub body_type: u32,
    /// Sleep state flags (`0` awake, bit 0 asleep, bits 1..2 pending wake).
    pub sleep_state: u32,
    /// Accumulated world-space force `[fx, fy, fz]`.
    pub force: [f32; 3],
    /// Gravity multiplier.
    pub gravity_scale: f32,
    /// Accumulated world-space torque `[tx, ty, tz]`.
    pub torque: [f32; 3],
    /// Linear damping rate (1/s).
    pub linear_damping: f32,
    /// Angular damping rate (1/s).
    pub angular_damping: f32,
    /// Extra integrate flags (`EXTRA_FLAG_*`).
    pub extra_flags: u32,
}

/// Global step parameters for [`integrate_body_oracle`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct IntegrateStepParams {
    /// Substep duration `h = dt / substeps` (seconds).
    pub h: f32,
    /// Reciprocal of the full frame step `1.0 / dt` (used by `MAX_ROTATION * inv_dt`).
    pub inv_dt: f32,
    /// World gravity `[gx, gy, gz]` (m/s²).
    pub gravity: [f32; 3],
    /// Linear speed cap (m/s).
    pub max_linear_speed: f32,
}

impl Default for IntegrateStepParams {
    fn default() -> Self {
        let dt = 1.0 / 60.0;
        Self {
            h: dt,
            inv_dt: 60.0,
            gravity: [0.0, -10.0, 0.0],
            max_linear_speed: 400.0,
        }
    }
}

/// Output of one substep of [`integrate_body_oracle`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct IntegrateBodyOutput {
    /// Updated center-of-mass world position `[x, y, z]`.
    pub position: [f32; 3],
    /// Updated unit orientation quaternion `[x, y, z, w]`.
    pub orientation: [f32; 4],
    /// Updated linear velocity `[vx, vy, vz]`.
    pub linear_velocity: [f32; 3],
    /// Updated body-frame angular velocity `[wx, wy, wz]`.
    pub angular_velocity: [f32; 3],
    /// `true` if the body was integrated (dynamic and not asleep); `false` if skipped.
    pub moved: bool,
}

/// Per-body input for [`sleep_body_oracle`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SleepBodyInput {
    /// Body type (`0` dynamic, `1` kinematic).
    pub body_type: u32,
    /// Current sleep state bitfield (`flags.z`).
    pub sleep_state: u32,
    /// Linear velocity `[vx, vy, vz]`.
    pub linear_velocity: [f32; 3],
    /// Body-frame angular velocity `[wx, wy, wz]`.
    pub angular_velocity: [f32; 3],
    /// Sleep speed threshold (m/s).
    pub sleep_threshold: f32,
    /// Accumulated sleep time (seconds).
    pub sleep_time: f32,
    /// Uploaded wake flags (`WAKE_FLAG_*`).
    pub wake_flags: u32,
    /// Whether this body may sleep (`true` when `enable_sleep != 0`).
    pub enable_sleep: bool,
    /// Per-axis shape reach for angular arc speed.
    pub max_extent: [f32; 3],
}

/// Global parameters for [`sleep_body_oracle`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SleepStepParams {
    /// Frame duration `dt` (seconds).
    pub dt: f32,
    /// Minimum accumulated rest duration before marking asleep (seconds).
    pub time_to_sleep: f32,
    /// Whether world-level sleeping is enabled.
    pub world_enable_sleep: bool,
}

/// Output of [`sleep_body_oracle`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SleepBodyOutput {
    /// Updated sleep state (`0` awake, `1` asleep).
    pub sleep_state: u32,
    /// Updated accumulated sleep time.
    pub sleep_time: f32,
    /// Updated wake flags (always cleared to `0` on dynamic bodies).
    pub wake_flags: u32,
}

/// Runs the documented CPU oracle for one integrate substep.
#[must_use]
pub fn integrate_body_oracle(
    input: &IntegrateBodyInput,
    params: &IntegrateStepParams,
) -> IntegrateBodyOutput {
    let wake_mask = SLEEP_FLAG_WAKE_NEIGHBOR | SLEEP_FLAG_WAKE_KINEMATIC;
    let asleep = (input.sleep_state & SLEEP_STATE_ASLEEP) != 0;
    let waking = (input.sleep_state & wake_mask) != 0;
    if input.body_type != BODY_TYPE_DYNAMIC || input.inv_mass <= 0.0 || (asleep && !waking) {
        return IntegrateBodyOutput {
            position: input.position,
            orientation: input.orientation,
            linear_velocity: input.linear_velocity,
            angular_velocity: input.angular_velocity,
            moved: false,
        };
    }

    let h = params.h;
    let linear_damping = if input.linear_damping == 0.0 {
        1.0
    } else {
        1.0 / (1.0 + h * input.linear_damping)
    };
    let angular_damping = if input.angular_damping == 0.0 {
        1.0
    } else {
        1.0 / (1.0 + h * input.angular_damping)
    };
    let gravity_scale = if input.inv_mass > 0.0 {
        input.gravity_scale
    } else {
        0.0
    };
    let s_force = h * input.inv_mass;
    let s_grav = h * gravity_scale;
    let mut dv = [
        s_force * input.force[0] + s_grav * params.gravity[0],
        s_force * input.force[1] + s_grav * params.gravity[1],
        s_force * input.force[2] + s_grav * params.gravity[2],
    ];
    let locks = (input.extra_flags >> EXTRA_FLAG_MOTION_LOCKS_SHIFT) & 0x3f;
    dv = mask_axes(dv, locks & 0x7);

    let torque_body = quat_inv_rotate(input.orientation, input.torque);
    let dw = [
        h * (input.inv_inertia_body[0] * torque_body[0]),
        h * (input.inv_inertia_body[1] * torque_body[1]),
        h * (input.inv_inertia_body[2] * torque_body[2]),
    ];

    let mut v = [
        dv[0] + linear_damping * input.linear_velocity[0],
        dv[1] + linear_damping * input.linear_velocity[1],
        dv[2] + linear_damping * input.linear_velocity[2],
    ];
    let mut w = [
        dw[0] + angular_damping * input.angular_velocity[0],
        dw[1] + angular_damping * input.angular_velocity[1],
        dw[2] + angular_damping * input.angular_velocity[2],
    ];
    if locks != 0 {
        v = mask_axes(v, locks & 0x7);
        w = mask_axes(w, (locks >> 3) & 0x7);
    }

    let max_linear_speed = params.max_linear_speed;
    let max_linear_speed_sq = max_linear_speed * max_linear_speed;
    let v2 = v[0] * v[0] + v[1] * v[1] + v[2] * v[2];
    if v2 > max_linear_speed_sq {
        let scale = max_linear_speed / v2.sqrt();
        v = [scale * v[0], scale * v[1], scale * v[2]];
    }

    let max_angular_speed = (0.25 * PI) * params.inv_dt;
    debug_assert_eq!(MAX_ROTATION, 0.25 * PI);
    let max_angular_speed_sq = max_angular_speed * max_angular_speed;
    let allow_fast_rotation = (input.extra_flags & EXTRA_FLAG_ALLOW_FAST_ROTATION) != 0;
    let w2 = w[0] * w[0] + w[1] * w[1] + w[2] * w[2];
    if w2 > max_angular_speed_sq && !allow_fast_rotation {
        let scale = max_angular_speed / w2.sqrt();
        w = [scale * w[0], scale * w[1], scale * w[2]];
    }

    let dp = [h * v[0], h * v[1], h * v[2]];
    let pos_new = [
        input.position[0] + dp[0],
        input.position[1] + dp[1],
        input.position[2] + dp[2],
    ];

    let w_world = quat_rotate(input.orientation, w);
    let dr = [h * w_world[0], h * w_world[1], h * w_world[2]];
    let dq = quat_normalize([0.5 * dr[0], 0.5 * dr[1], 0.5 * dr[2], 1.0]);
    let q_new = quat_normalize(quat_mul(dq, input.orientation));

    IntegrateBodyOutput {
        position: pos_new,
        orientation: q_new,
        linear_velocity: v,
        angular_velocity: w,
        moved: true,
    }
}

/// Runs the documented CPU oracle for one sleep pass.
#[must_use]
pub fn sleep_body_oracle(input: &SleepBodyInput, params: &SleepStepParams) -> SleepBodyOutput {
    if input.body_type != BODY_TYPE_DYNAMIC {
        return SleepBodyOutput {
            sleep_state: input.sleep_state,
            sleep_time: input.sleep_time,
            wake_flags: input.wake_flags,
        };
    }
    let wake_bits = SLEEP_FLAG_WAKE_NEIGHBOR | SLEEP_FLAG_WAKE_KINEMATIC;
    if input.wake_flags != 0 || (input.sleep_state & wake_bits) != 0 {
        return SleepBodyOutput {
            sleep_state: SLEEP_STATE_AWAKE,
            sleep_time: 0.0,
            wake_flags: 0,
        };
    }
    if !params.world_enable_sleep || !input.enable_sleep {
        return SleepBodyOutput {
            sleep_state: SLEEP_STATE_AWAKE,
            sleep_time: 0.0,
            wake_flags: 0,
        };
    }
    if (input.sleep_state & SLEEP_STATE_ASLEEP) != 0 {
        return SleepBodyOutput {
            sleep_state: SLEEP_STATE_ASLEEP,
            sleep_time: input.sleep_time,
            wake_flags: 0,
        };
    }
    let v = input.linear_velocity;
    let w = [
        input.angular_velocity[0].abs(),
        input.angular_velocity[1].abs(),
        input.angular_velocity[2].abs(),
    ];
    let e = input.max_extent;
    let arc = [
        w[1] * e[2] + w[2] * e[1],
        w[2] * e[0] + w[0] * e[2],
        w[0] * e[1] + w[1] * e[0],
    ];
    let v_len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    let arc_len = (arc[0] * arc[0] + arc[1] * arc[1] + arc[2] * arc[2]).sqrt();
    let speed = v_len + arc_len;
    if speed > input.sleep_threshold {
        SleepBodyOutput {
            sleep_state: SLEEP_STATE_AWAKE,
            sleep_time: 0.0,
            wake_flags: 0,
        }
    } else {
        let next_time = input.sleep_time + params.dt;
        let state = if next_time >= params.time_to_sleep {
            SLEEP_STATE_ASLEEP
        } else {
            SLEEP_STATE_AWAKE
        };
        SleepBodyOutput {
            sleep_state: state,
            sleep_time: next_time,
            wake_flags: 0,
        }
    }
}

/// Returns the IEEE-754 ULP distance between two finite `f32` values (or `u32::MAX` if either is
/// non-finite).
#[must_use]
pub fn ulp_distance_f32(a: f32, b: f32) -> u32 {
    if !a.is_finite() || !b.is_finite() {
        return u32::MAX;
    }
    if a == 0.0 && b == 0.0 {
        return 0;
    }
    let to_ordered = |x: f32| -> u32 {
        let bits = x.to_bits();
        if (bits & 0x8000_0000) != 0 {
            !bits
        } else {
            bits ^ 0x8000_0000
        }
    };
    to_ordered(a).abs_diff(to_ordered(b))
}

fn mask_axes(v: [f32; 3], mask: u32) -> [f32; 3] {
    [
        if (mask & 1) != 0 { 0.0 } else { v[0] },
        if (mask & 2) != 0 { 0.0 } else { v[1] },
        if (mask & 4) != 0 { 0.0 } else { v[2] },
    ]
}

fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn quat_rotate(q: [f32; 4], v: [f32; 3]) -> [f32; 3] {
    let qv = [q[0], q[1], q[2]];
    let s = q[3];
    let t1 = cross(qv, v);
    let t2 = [t1[0] + s * v[0], t1[1] + s * v[1], t1[2] + s * v[2]];
    let t3 = cross(qv, t2);
    [v[0] + 2.0 * t3[0], v[1] + 2.0 * t3[1], v[2] + 2.0 * t3[2]]
}

fn quat_inv_rotate(q: [f32; 4], v: [f32; 3]) -> [f32; 3] {
    let qv = [q[0], q[1], q[2]];
    let s = q[3];
    let t1 = cross(qv, v);
    let t2 = [t1[0] - s * v[0], t1[1] - s * v[1], t1[2] - s * v[2]];
    let t3 = cross(qv, t2);
    [v[0] + 2.0 * t3[0], v[1] + 2.0 * t3[1], v[2] + 2.0 * t3[2]]
}

fn quat_mul(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    let av = [a[0], a[1], a[2]];
    let bv = [b[0], b[1], b[2]];
    let c = cross(av, bv);
    let vx = (c[0] + a[3] * bv[0]) + b[3] * av[0];
    let vy = (c[1] + a[3] * bv[1]) + b[3] * av[1];
    let vz = (c[2] + a[3] * bv[2]) + b[3] * av[2];
    let s = a[3] * b[3] - (av[0] * bv[0] + av[1] * bv[1] + av[2] * bv[2]);
    [vx, vy, vz, s]
}

fn quat_normalize(q: [f32; 4]) -> [f32; 4] {
    let l2 = (q[0] * q[0] + q[1] * q[1] + q[2] * q[2]) + q[3] * q[3];
    if l2 > TINY_SQ {
        let k = 1.0 / l2.sqrt();
        [k * q[0], k * q[1], k * q[2], k * q[3]]
    } else {
        [0.0, 0.0, 0.0, 1.0]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{BODY_TYPE_KINEMATIC, WAKE_FLAG_AWAKE_NEIGHBOR};

    #[test]
    fn kinematic_and_sleeping_bodies_are_skipped() {
        let params = IntegrateStepParams::default();
        let kin = IntegrateBodyInput {
            position: [1.0, 2.0, 3.0],
            orientation: [0.0, 0.0, 0.0, 1.0],
            linear_velocity: [10.0, -5.0, 2.0],
            body_type: BODY_TYPE_KINEMATIC,
            inv_mass: 0.0,
            ..IntegrateBodyInput::default()
        };
        let out = integrate_body_oracle(&kin, &params);
        assert!(!out.moved);
        assert_eq!(out.position, kin.position);

        let asleep = IntegrateBodyInput {
            position: [1.0, 2.0, 3.0],
            orientation: [0.0, 0.0, 0.0, 1.0],
            linear_velocity: [0.01, 0.0, 0.0],
            body_type: BODY_TYPE_DYNAMIC,
            inv_mass: 1.0,
            sleep_state: SLEEP_STATE_ASLEEP,
            ..IntegrateBodyInput::default()
        };
        let out_asleep = integrate_body_oracle(&asleep, &params);
        assert!(!out_asleep.moved);
        assert_eq!(out_asleep.position, asleep.position);

        let waking = IntegrateBodyInput {
            sleep_state: SLEEP_STATE_ASLEEP | SLEEP_FLAG_WAKE_NEIGHBOR,
            ..asleep
        };
        let out_waking = integrate_body_oracle(&waking, &params);
        assert!(out_waking.moved);
        assert_ne!(out_waking.position, asleep.position);
    }

    #[test]
    fn linear_and_angular_speed_clamps_apply() {
        let params = IntegrateStepParams {
            h: 1.0 / 60.0,
            inv_dt: 60.0,
            gravity: [0.0; 3],
            max_linear_speed: 10.0,
        };
        let fast = IntegrateBodyInput {
            orientation: [0.0, 0.0, 0.0, 1.0],
            linear_velocity: [100.0, 0.0, 0.0],
            angular_velocity: [0.0, 500.0, 0.0],
            inv_mass: 1.0,
            inv_inertia_body: [1.0; 3],
            body_type: BODY_TYPE_DYNAMIC,
            ..IntegrateBodyInput::default()
        };
        let out = integrate_body_oracle(&fast, &params);
        assert!(out.moved);
        assert!((out.linear_velocity[0] - 10.0).abs() < 1e-5);
        let max_w = MAX_ROTATION * params.inv_dt;
        assert!((out.angular_velocity[1] - max_w).abs() < 1e-4);

        let fast_rot = IntegrateBodyInput {
            extra_flags: EXTRA_FLAG_ALLOW_FAST_ROTATION,
            ..fast
        };
        let out_fast_rot = integrate_body_oracle(&fast_rot, &params);
        assert!((out_fast_rot.angular_velocity[1] - 500.0).abs() < 1e-4);
    }

    #[test]
    fn sleep_oracle_accumulates_sleeps_and_wakes() {
        let params = SleepStepParams {
            dt: 0.25,
            time_to_sleep: 0.5,
            world_enable_sleep: true,
        };
        let mut s = SleepBodyInput {
            body_type: BODY_TYPE_DYNAMIC,
            sleep_state: SLEEP_STATE_AWAKE,
            linear_velocity: [0.01, 0.0, 0.0],
            angular_velocity: [0.0; 3],
            sleep_threshold: 0.05,
            sleep_time: 0.0,
            wake_flags: 0,
            enable_sleep: true,
            max_extent: [0.5; 3],
        };
        let o1 = sleep_body_oracle(&s, &params);
        assert_eq!(o1.sleep_state, SLEEP_STATE_AWAKE);
        assert_eq!(o1.sleep_time, 0.25);

        s.sleep_time = o1.sleep_time;
        let o2 = sleep_body_oracle(&s, &params);
        assert_eq!(o2.sleep_state, SLEEP_STATE_ASLEEP);
        assert_eq!(o2.sleep_time, 0.5);

        s.sleep_state = o2.sleep_state;
        s.sleep_time = o2.sleep_time;
        s.wake_flags = WAKE_FLAG_AWAKE_NEIGHBOR;
        let o3 = sleep_body_oracle(&s, &params);
        assert_eq!(o3.sleep_state, SLEEP_STATE_AWAKE);
        assert_eq!(o3.sleep_time, 0.0);
        assert_eq!(o3.wake_flags, 0);
    }

    #[test]
    fn ulp_distance_handles_edge_cases() {
        assert_eq!(ulp_distance_f32(0.0, -0.0), 0);
        assert_eq!(ulp_distance_f32(1.0, 1.0), 0);
        assert_eq!(ulp_distance_f32(1.0, f32::from_bits(1.0_f32.to_bits() + 3)), 3);
        assert_eq!(ulp_distance_f32(f32::NAN, 1.0), u32::MAX);
        assert_eq!(ulp_distance_f32(f32::INFINITY, 1.0), u32::MAX);
    }
}
