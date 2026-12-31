// SPDX-License-Identifier: MPL-2.0
//! Reusable body-axis, jet and spring arithmetic.

use super::{HoverClass, HoverParams, ZeroTie};
use crate::float::{det_max, det_min};
use crate::linalg::Vec3;
use crate::portable::{exp_neg, vec::toward_zero};

// Comparison clamps keep signed zero and NaN payloads when no bound replaces the input.
pub(super) const fn clamp_keep_bits(x: f32, lo: f32, hi: f32) -> f32 {
    let mut result = x;
    if result < lo {
        result = lo;
    }
    if result > hi {
        result = hi;
    }
    result
}

/// Inputs to one axis step; limits are positive and negative speed magnitudes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AxisStep {
    /// Current signed body-axis speed.
    pub speed: f32,
    /// Wanted signed speed.
    pub wanted: f32,
    /// Positive and negative speed magnitude limits.
    pub limits: [f32; 2],
    /// Coasting friction acceleration.
    pub friction: f32,
    /// Acceleration used to shed excess speed.
    pub shed: f32,
    /// Available horizontal control share.
    pub control: f32,
    /// Whether this axis uses constant sideways thrust without forward drag.
    pub strafe: bool,
    /// Input-magnitude share of thrust.
    pub drive: f32,
}

/// Signed thrust-balanced drag: `thrust * u * abs(u) / (limit * limit)`, left to right.
/// A nonpositive limit disables this drag term.
pub fn quad_drag(u: f32, limit: f32, p: &HoverClass) -> f32 {
    if limit > 0.0 {
        p.accel_thrust * u * u.abs() / (limit * limit)
    } else {
        0.0
    }
}

/// `stop * control * max(1 - speed / (forward_limit * edge_share), 0)`.
/// The edge product, quotient, subtraction, clamp and two products each round separately.
pub fn coast_friction(p: &HoverClass, speed: f32, control: f32, stop: f32, tuning: &HoverParams) -> f32 {
    let edge = p.veloc_forward * tuning.coast_stop_edge_mult;
    if edge <= 0.0 {
        return 0.0;
    }
    stop * control * det_max(1.0 - speed / edge, 0.0)
}

/// Advance one body axis by quadratic drag, opposing brake, thrust or excess-speed shed.
///
/// Drag is integrated explicitly from the old speed. A brake uses this budget, with products
/// and sums rounded left to right:
///
/// ```text
/// abs(drag) + brake * control * dt + friction * dt
/// ```
///
/// If braking reaches zero within the tick, the remaining fraction `1 - abs(speed) / budget`
/// accelerates toward the wanted speed. Strafe thrust has no drag below its wanted speed;
/// forward thrust subtracts the precomputed drag after adding the push. Coasts apply drag first,
/// then friction toward zero. No branch overshoots its wanted speed.
///
/// Universal forward drag is capped at the speed itself. When both the drag and the speed are
/// zero, [`crate::hover::HoverPolicy::zero_tie`] selects the sign of the cap.
pub fn axis_speed(axis: AxisStep, p: &HoverClass, tuning: &HoverParams) -> f32 {
    let AxisStep {
        speed: u,
        wanted: want,
        limits: [limit_pos, limit_neg],
        friction: fric,
        shed,
        control,
        strafe: strafe_axis,
        drive,
    } = axis;
    let limit = if u >= 0.0 { limit_pos } else { limit_neg };
    let drag = if tuning.universal_drag >= 0.5 && !strafe_axis && u >= 0.0 {
        let cap = tuning.air_drag * u * u * tuning.quadratic_drag * control * tuning.dt();
        if tuning.policy.zero_tie == ZeroTie::SecondOperand && cap == 0.0 && u == 0.0 {
            u
        } else {
            det_min(cap, u)
        }
    } else {
        tuning.drag_fraction * quad_drag(u, limit, p) * tuning.quadratic_drag * control * tuning.dt()
    };
    if want == 0.0 {
        return toward_zero(u - drag, fric * tuning.dt());
    }
    let sign = if want > 0.0 { 1.0 } else { -1.0 };
    if u != 0.0 && (u > 0.0) != (want > 0.0) {
        let budget = drag.abs() + p.accel_brake * control * tuning.dt() + fric * tuning.dt();
        if u.abs() >= budget {
            return toward_zero(u, budget);
        }
        let rest = 1.0 - u.abs() / budget;
        let push = if strafe_axis { tuning.strafe_thrust } else { 1.0 };
        let u = sign * push * drive * p.accel_thrust * control * tuning.dt() * rest;
        return if u * sign > want * sign { want } else { u };
    }
    if u * sign >= want * sign {
        return want + toward_zero(u - want, shed * control * tuning.dt());
    }
    if strafe_axis {
        let u = u + sign * tuning.strafe_thrust * drive * p.accel_thrust * control * tuning.dt();
        return if u * sign > want * sign { want } else { u };
    }
    let u = u + sign * drive * p.accel_thrust * control * tuning.dt() - drag;
    if u * sign > want * sign { want } else { u }
}

/// Upward jet acceleration: `(gain * jump_accel) * exp_neg((clearance - rest) / fade)`.
/// Fade is either the distance parameter or its product with rest height, selected by the switch.
/// The portable exponential clamps a negative exponent argument to zero; a nonpositive fade
/// disables the jet. Each product and the division round separately before the next operation.
pub fn jet_accel(p: &HoverClass, clearance: f32, tuning: &HoverParams) -> f32 {
    let fade = if tuning.jump_jet_fade_per_altitude >= 0.5 {
        tuning.jump_jet_fade * p.altitude
    } else {
        tuning.jump_jet_fade
    };
    if fade <= 0.0 {
        return 0.0;
    }
    tuning.jump_jet_gain * p.accel_jump * exp_neg((clearance - p.altitude) / fade)
}
/// Replace each non-finite velocity component with zero; the bool reports any replacement.
/// Finite components, including the sign of zero, retain their bits.
pub fn finite_velocity(v: Vec3) -> (Vec3, bool) {
    let finite = |x: f32| if x.is_finite() { x } else { 0.0 };
    (
        Vec3::new(finite(v.x), finite(v.y), finite(v.z)),
        !(v.x.is_finite() && v.y.is_finite() && v.z.is_finite()),
    )
}

/// Spring acceleration in a fixed operation order.
///
/// `None` evaluates `(stiffness * error) - (damping * rate)`. `Some(bias)` evaluates
/// `(bias + (stiffness * error)) - (damping * rate)`. Each product, addition and subtraction
/// rounds separately. Omitting bias performs no zero addition, preserving signed-zero behavior.
pub fn spring_accel(stiffness: f32, error: f32, damping: f32, rate: f32, bias: Option<f32>) -> f32 {
    match bias {
        Some(bias) => bias + stiffness * error - damping * rate,
        None => stiffness * error - damping * rate,
    }
}

/// Total lift before gravity, with each operation rounded in the displayed order:
///
/// ```text
/// gravity + (omega * omega) * (rest - clearance) - ((2 * zeta) * omega) * rate
/// ```
///
/// The integrator subtracts gravity and adds the jet after any no-pull clamp.
pub fn ground_spring(clearance: f32, rate: f32, rest: f32, omega: f32, zeta: f32, gravity: f32) -> f32 {
    let k = omega * omega;
    let c = 2.0 * zeta * omega;
    spring_accel(k, rest - clearance, c, rate, Some(gravity))
}
