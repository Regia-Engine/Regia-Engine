// SPDX-License-Identifier: MPL-2.0
//! The brush (Fiala) tire with combined slip (ADR-10567).
//!
//! Public sources: H. B. Pacejka, *Tire and Vehicle Dynamics*, 3rd ed. (2012), § 3.2 (the brush
//! model, theoretical slip, the combined-slip brush force); J. Svendenius, *Tire Modeling and
//! Friction Estimation*, PhD thesis, Lund University (2007), ch. 3; E. Fiala (1954), the cubic
//! polynomial of the brush model with a parabolic pressure distribution. Original code.
//!
//! The contact patch moves over the ground at `(u, v)` (along the wheel's heading and to its
//! right) while the tread rolls at `roll_speed = ω R`. With the rolling speed
//! `Vr = max(|ω R|, low_speed_m_s)` the theoretical slips are
//!
//! ```text
//! σx = (u − ω R) / Vr        σy = v / Vr
//! ```
//!
//! With the load-scaled stiffnesses `Cx = long_stiffness · Fz` and `Cy = cornering_stiffness · Fz`,
//! `s = |(Cx σx, Cy σy)|` and the friction cap `μ Fz`, the force magnitude is
//!
//! ```text
//! F(s) = s − s² / (3 μ Fz) + s³ / (27 μ² Fz²)      for s < 3 μ Fz
//! F(s) = μ Fz                                       otherwise
//! ```
//!
//! (`F` is linear with slope 1 at small slip and reaches the cap with zero slope), directed against
//! the slip: `Fx = −F Cx σx / s`, `Fy = −F Cy σy / s`. A positive `Fx` pushes the wheel forward
//! (drive), a positive `Fy` pushes it to its right.
//!
//! The floor `low_speed_m_s` on the rolling speed keeps the slips finite at a stand-still.
//!
//! # The transient tire ([`transient`], what the vehicle steps)
//!
//! [`brush`] answers the steady state. A vehicle steps [`transient`] instead: the tread's
//! deflection `d` (meters, along the heading and to the right) integrates the patch's sliding
//! velocity `Vs = (u − ω R, v)` and relaxes over the rolling distance (the first-order relaxation-
//! length model: Pacejka, § 7.2; the bristle picture of the LuGre model, Canudas de Wit et al.,
//! IEEE TAC 40(3), 1995):
//!
//! ```text
//! d' = Vs − (|u| / L) d          (L = relaxation_length_m; implicit in the relaxation)
//! σ = d / L                      (the transient slips, fed to the brush curve)
//! ```
//!
//! At speed `σ` settles on the steady slip `Vs / |u|` within a few relaxation lengths. At a
//! stand-still the relaxation stops and `d` holds: a braked wheel on a slope is a stiff spring and
//! does not creep. Below `low_speed_m_s` a damper `standstill_damping · Fz · Vs` fades in (to zero
//! at `low_speed_m_s`), so that spring settles instead of ringing. A sliding tire holds its
//! deflection at the brush curve's saturation, and the total force never passes `μ Fz`.

use crate::float::det_max;
use crate::math;

use super::super::{FieldRange, GroundParamsError};

/// The tire's tuning numbers, shared by the four wheels of a vehicle.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct TireParams {
    /// Friction coefficient `μ` (peak equals sliding in the brush model). Valid: above 0, at most 3.
    pub mu: f32,
    /// Longitudinal slip stiffness per newton of load (`Cx / Fz`, per unit slip). Valid: above 0,
    /// at most 100.
    pub long_stiffness: f32,
    /// Cornering stiffness per newton of load (`Cy / Fz`, per unit `tan α`). Valid: above 0, at most
    /// 100.
    pub cornering_stiffness: f32,
    /// Floor on the rolling speed in [`brush`]'s slip denominators, and the speed below which the
    /// transient tire's stand-still damper fades in, m/s. Valid: 0.1 to 10.
    pub low_speed_m_s: f32,
    /// Relaxation length of the transient tire, meters. Valid: 0.01 to 5.
    pub relaxation_length_m: f32,
    /// Stand-still damping of the transient tire per newton of load, s/m (N per m/s of sliding,
    /// per N of load). Valid: 0 to 100.
    pub standstill_damping: f32,
}

impl TireParams {
    /// A road tire on dry asphalt: μ 1.0, `Cx/Fz` 18, `Cy/Fz` 14, a 1.5 m/s low-speed floor, a
    /// 0.3 m relaxation length and 3 s/m of stand-still damping.
    pub const DEFAULT: TireParams = TireParams {
        mu: 1.0,
        long_stiffness: 18.0,
        cornering_stiffness: 14.0,
        low_speed_m_s: 1.5,
        relaxation_length_m: 0.3,
        standstill_damping: 3.0,
    };

    /// The fields and their valid ranges, in field order.
    pub const RANGES: [FieldRange; 6] = [
        FieldRange::open("tire.mu", 0.0, 3.0),
        FieldRange::open("tire.long_stiffness", 0.0, 100.0),
        FieldRange::open("tire.cornering_stiffness", 0.0, 100.0),
        FieldRange::closed("tire.low_speed_m_s", 0.1, 10.0),
        FieldRange::closed("tire.relaxation_length_m", 0.01, 5.0),
        FieldRange::closed("tire.standstill_damping", 0.0, 100.0),
    ];

    /// `Ok` when every field is finite and in range; otherwise the first bad field.
    pub fn validate(&self) -> Result<(), GroundParamsError> {
        let values = [
            self.mu,
            self.long_stiffness,
            self.cornering_stiffness,
            self.low_speed_m_s,
            self.relaxation_length_m,
            self.standstill_damping,
        ];
        for (range, value) in Self::RANGES.iter().zip(values) {
            range.check(value)?;
        }
        Ok(())
    }
}

impl Default for TireParams {
    fn default() -> Self {
        TireParams::DEFAULT
    }
}

/// One tire evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct TireForce {
    /// Force along the wheel's heading, newtons (positive forward).
    pub fx: f32,
    /// Force along the wheel's right, newtons (positive right).
    pub fy: f32,
    /// Theoretical longitudinal slip `σx` (positive when the patch slides forward over the ground,
    /// as under braking).
    pub slip_x: f32,
    /// Theoretical lateral slip `σy` (`tan α` at speed; positive when the patch slides right).
    pub slip_y: f32,
    /// `dFx / d(ω R)` as the secant `F(s)/s · Cx / Vr`, newtons per (m/s): the slope the wheel-spin
    /// integration treats implicitly. The secant is never below the tangent of the concave brush
    /// curve, so the implicit step never under-damps.
    pub stiffness_x: f32,
}

/// The brush tire force for the load `load` (newtons) with the patch moving at `(u, v)` m/s and
/// the tread rolling at `roll_speed` m/s (see the module docs). A load that is not above 0 gives
/// no force and no slip.
pub fn brush(params: &TireParams, load: f32, u: f32, v: f32, roll_speed: f32) -> TireForce {
    if load.is_nan() || load <= 0.0 {
        return TireForce::default();
    }
    let vr = det_max(roll_speed.abs(), params.low_speed_m_s);
    let slip_x = (u - roll_speed) / vr;
    let slip_y = v / vr;
    let cx = params.long_stiffness * load;
    let cy = params.cornering_stiffness * load;
    let ax = cx * slip_x;
    let ay = cy * slip_y;
    let s = math::sqrt(ax * ax + ay * ay);
    let cap = params.mu * load;
    let f = if s >= 3.0 * cap {
        cap
    } else {
        s - s * s / (3.0 * cap) + s * s * s / (27.0 * cap * cap)
    };
    let secant = if s > 0.0 { f / s } else { 1.0 };
    TireForce {
        fx: -(ax * secant),
        fy: -(ay * secant),
        slip_x,
        slip_y,
        stiffness_x: cx * secant / vr,
    }
}

/// One [`transient`] evaluation: the force and the deflection to keep for the next sub-step.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct TransientTire {
    /// The force (`slip_x`/`slip_y` are the transient slips `d / L`; `stiffness_x` is
    /// `dFx / d(ω R)` over the sub-step, for the implicit spin update).
    pub force: TireForce,
    /// The tread deflection after the sub-step `[along, right]`, meters.
    pub deflection: [f32; 2],
}

/// The transient brush tire over one sub-step of `h` seconds (see the module docs): the deflection
/// `deflection` integrates the patch's sliding velocity `(u − roll_speed, v)`, relaxes by `|u| / L`,
/// is held at the brush curve's saturation while sliding, and feeds the brush curve; the stand-
/// still damper fades in below `low_speed_m_s`. A load that is not above 0 gives no force and no
/// deflection.
pub fn transient(
    params: &TireParams,
    load: f32,
    deflection: [f32; 2],
    u: f32,
    v: f32,
    roll_speed: f32,
    h: f32,
) -> TransientTire {
    if load.is_nan() || load <= 0.0 {
        return TransientTire::default();
    }
    let length = params.relaxation_length_m;
    let slide_x = u - roll_speed;
    let slide_y = v;
    let relax = 1.0 + h * u.abs() / length;
    let mut dx = (deflection[0] + slide_x * h) / relax;
    let mut dy = (deflection[1] + slide_y * h) / relax;
    let cx = params.long_stiffness * load;
    let cy = params.cornering_stiffness * load;
    let cap = params.mu * load;
    let mut ax = cx * (dx / length);
    let mut ay = cy * (dy / length);
    let mut s = math::sqrt(ax * ax + ay * ay);
    let limit = 3.0 * cap;
    let sliding = s > limit;
    if sliding {
        // Sliding: the tread holds the deflection where the brush curve saturates.
        let keep = limit / s;
        dx *= keep;
        dy *= keep;
        ax *= keep;
        ay *= keep;
        s = limit;
    }
    let f = if s >= limit {
        cap
    } else {
        s - s * s / (3.0 * cap) + s * s * s / (27.0 * cap * cap)
    };
    let secant = if s > 0.0 { f / s } else { 1.0 };
    let fade = if u.abs() < params.low_speed_m_s {
        1.0 - u.abs() / params.low_speed_m_s
    } else {
        0.0
    };
    let damping = params.standstill_damping * load * fade;
    let mut fx = -(ax * secant) - damping * slide_x;
    let mut fy = -(ay * secant) - damping * slide_y;
    let total = math::sqrt(fx * fx + fy * fy);
    if total > cap {
        let keep = cap / total;
        fx *= keep;
        fy *= keep;
    }
    // d Fx / d(roll): through the deflection (zero while sliding) and the damper.
    let through_deflection = if sliding {
        0.0
    } else {
        cx / length * secant * h / relax
    };
    TransientTire {
        force: TireForce {
            fx,
            fy,
            slip_x: dx / length,
            slip_y: dy / length,
            stiffness_x: through_deflection + damping,
        },
        deflection: [dx, dy],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_slip_is_linear_and_large_slip_saturates_at_mu_load() {
        let p = TireParams::DEFAULT;
        let load = 4000.0;
        // 0.2 % drive slip at 20 m/s: linear, `Cx * 0.04 / 20.04`.
        let small = brush(&p, load, 20.0, 0.0, 20.04);
        let linear = p.long_stiffness * load * 0.04 / 20.04;
        assert!((small.fx - linear).abs() / linear < 0.02, "{small:?} vs {linear}");
        // A locked wheel at 20 m/s slides at the cap.
        let locked = brush(&p, load, 20.0, 0.0, 0.0);
        assert!((locked.fx + p.mu * load).abs() <= 1e-6 * load, "{locked:?}");
        assert_eq!(locked.fy, 0.0);
        // Pure cornering at 10° slip: saturated, pointing left (against a rightward slide).
        let side = brush(&p, load, 20.0, 20.0 * 0.176, 20.0);
        assert!(side.fy < 0.0 && side.fy >= -p.mu * load);
    }

    #[test]
    fn combined_slip_never_exceeds_the_friction_circle() {
        let p = TireParams::DEFAULT;
        for i in 0..200 {
            let t = i as f32 * 0.137;
            let u = 15.0 * math::cos(t);
            let v = 6.0 * math::sin(1.3 * t);
            let roll = 15.0 + 10.0 * math::sin(0.7 * t);
            let f = brush(&p, 3000.0, u, v, roll);
            let mag = math::sqrt(f.fx * f.fx + f.fy * f.fy);
            assert!(mag <= p.mu * 3000.0 * 1.0001, "{i}: {f:?}");
            assert!(f.stiffness_x >= 0.0);
        }
    }

    #[test]
    fn the_transient_tire_settles_on_the_steady_slip_and_holds_at_a_stand_still() {
        let p = TireParams::DEFAULT;
        let h = 1.0 / 240.0;
        // Rolling at 20 m/s with 2 % lateral slip: after many relaxation lengths, the steady force.
        let mut d = [0.0, 0.0];
        let mut last = TireForce::default();
        for _ in 0..480 {
            let t = transient(&p, 3000.0, d, 20.0, 0.4, 20.0, h);
            d = t.deflection;
            last = t.force;
        }
        let steady = brush(&p, 3000.0, 20.0, 0.4, 20.0);
        assert!(
            (last.fy - steady.fy).abs() < 0.01 * steady.fy.abs(),
            "{last:?} vs {steady:?}"
        );
        // A locked wheel pushed by 600 N at a stand-still: the deflection takes the load as a
        // spring and the patch stops (no creep).
        let mut d = [0.0, 0.0];
        let mut u = 0.0_f32;
        let mut x = 0.0_f32;
        let mass = 300.0;
        for _ in 0..2400 {
            let t = transient(&p, 3000.0, d, u, 0.0, 0.0, h);
            d = t.deflection;
            u += (600.0 + t.force.fx) / mass * h;
            x += u * h;
        }
        assert!(u.abs() < 1e-3, "patch speed {u}");
        assert!(x > 0.0 && x < 0.01, "held within the tread deflection: {x}");
        // Sliding never passes the friction circle.
        let slide = transient(&p, 3000.0, [0.0, 0.0], 20.0, 3.0, 0.0, h);
        let mag = math::sqrt(slide.force.fx * slide.force.fx + slide.force.fy * slide.force.fy);
        assert!(mag <= p.mu * 3000.0 * 1.0001);
    }

    #[test]
    fn no_load_no_force() {
        assert_eq!(
            brush(&TireParams::DEFAULT, 0.0, 5.0, 1.0, 0.0),
            TireForce::default()
        );
        assert_eq!(
            brush(&TireParams::DEFAULT, f32::NAN, 5.0, 1.0, 0.0),
            TireForce::default()
        );
    }
}
