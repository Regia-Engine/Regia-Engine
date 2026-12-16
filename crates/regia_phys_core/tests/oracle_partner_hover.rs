// SPDX-License-Identifier: MPL-2.0
//! Bitwise differential checks of the body-axis and jet primitives.
//!
//! Reference expressions retain their original arithmetic and branch order. Types and settings
//! are supplied by the fixture; the runtime implementation takes the structured axis record.

#[path = "support/rng.rs"]
mod rng;
use regia_phys_core::hover::{self, AxisStep, HoverClass, HoverParams};

trait Fixture {
    fn partner_fixture() -> Self;
}
impl Fixture for HoverParams {
    fn partner_fixture() -> Self {
        Self::default()
    }
}

#[allow(
    clippy::disallowed_methods,
    reason = "test-only reference float operations; ADR-15417"
)]
mod source {
    use regia_phys_core::hover::{HoverClass as HoverParams, HoverParams as HoverTuning};
    use regia_phys_core::portable::{exp_neg, vec::toward_zero};
    const DT: f32 = 1.0 / 60.0;
    pub(super) fn ground_speed(fall: f32, terrain: f32) -> f32 {
        fall.max(terrain)
    }
    pub(super) fn omega_at(p: &HoverParams, speed: f32) -> f32 {
        let frac = if p.veloc_forward > 0.0 {
            (speed / p.veloc_forward).min(1.0)
        } else {
            0.0
        };
        p.omega_spin + (p.omega_turn - p.omega_spin) * frac
    }
    pub(super) fn omega_blend(p: &HoverParams, drive: f32) -> f32 {
        p.omega_spin + (p.omega_turn - p.omega_spin) * drive.clamp(0.0, 1.0)
    }
    pub(super) fn quad_drag(u: f32, limit: f32, p: &HoverParams) -> f32 {
        if limit > 0.0 {
            p.accel_thrust * u * u.abs() / (limit * limit)
        } else {
            0.0
        }
    }

    pub(super) fn coast_friction(
        p: &HoverParams,
        speed: f32,
        control: f32,
        stop: f32,
        tuning: &HoverTuning,
    ) -> f32 {
        let edge = p.veloc_forward * tuning.coast_stop_edge_mult;
        if edge <= 0.0 {
            return 0.0;
        }
        stop * control * (1.0 - speed / edge).max(0.0)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "exact reference function signature; ADR-15417"
    )]
    pub(super) fn axis_speed(
        u: f32,
        want: f32,
        limit_pos: f32,
        limit_neg: f32,
        fric: f32,
        p: &HoverParams,
        shed: f32,
        control: f32,
        strafe_axis: bool,
        drive: f32,
        tuning: &HoverTuning,
    ) -> f32 {
        let limit = if u >= 0.0 { limit_pos } else { limit_neg };
        let drag = if tuning.universal_drag >= 0.5 && !strafe_axis && u >= 0.0 {
            (tuning.air_drag * u * u * tuning.quadratic_drag * control * DT).min(u)
        } else {
            tuning.drag_fraction * quad_drag(u, limit, p) * tuning.quadratic_drag * control * DT
        };
        if want == 0.0 {
            return toward_zero(u - drag, fric * DT);
        }
        let sign = if want > 0.0 { 1.0 } else { -1.0 };
        if u != 0.0 && (u > 0.0) != (want > 0.0) {
            let budget = drag.abs() + p.accel_brake * control * DT + fric * DT;
            if u.abs() >= budget {
                return toward_zero(u, budget);
            }
            let rest = 1.0 - u.abs() / budget;
            let push = if strafe_axis { tuning.strafe_thrust } else { 1.0 };
            let u = sign * push * drive * p.accel_thrust * control * DT * rest;
            return if u * sign > want * sign { want } else { u };
        }
        if u * sign >= want * sign {
            return want + toward_zero(u - want, shed * control * DT);
        }
        if strafe_axis {
            let u = u + sign * tuning.strafe_thrust * drive * p.accel_thrust * control * DT;
            return if u * sign > want * sign { want } else { u };
        }
        let u = u + sign * drive * p.accel_thrust * control * DT - drag;
        if u * sign > want * sign { want } else { u }
    }

    pub(super) fn jet_accel(p: &HoverParams, clearance: f32, tuning: &HoverTuning) -> f32 {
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
}

fn same(a: f32, b: f32, label: &str) {
    assert_eq!(a.to_bits(), b.to_bits(), "{label}: {a:?} != {b:?}");
}

#[test]
fn hover_primitives_match_reference_for_12000_seeded_cases() {
    let mut rng = rng::Rng::new(0x684f_5652);
    for i in 0..12_000u32 {
        let class = HoverClass {
            altitude: 0.5 + rng.f32() * 4.0,
            veloc_forward: 1.0 + rng.f32() * 16.0,
            veloc_reverse: 1.0 + rng.f32() * 8.0,
            accel_thrust: rng.f32() * 16.0,
            accel_brake: rng.f32() * 32.0,
            accel_jump: rng.f32() * 8.0,
            omega_spin: rng.f32() * 4.0,
            omega_turn: rng.f32() * 2.0,
            ..HoverClass::default()
        };
        let p = HoverParams {
            universal_drag: if i.is_multiple_of(2) { 1.0 } else { 0.0 },
            air_drag: rng.f32() * 0.125,
            quadratic_drag: rng.f32() * 2.0,
            coast_stop_edge_mult: rng.f32(),
            jump_jet_fade_per_altitude: if i.is_multiple_of(3) { 1.0 } else { 0.0 },
            jump_jet_gain: rng.f32() * 2.0,
            ..HoverParams::partner_fixture()
        };
        let speed = (rng.f32() - 0.5) * 64.0;
        let limit = if i.is_multiple_of(11) {
            0.0
        } else {
            rng.f32() * 16.0
        };
        let control = rng.f32();
        let friction = rng.f32() * 4.0;
        same(
            hover::quad_drag(speed, limit, &class),
            source::quad_drag(speed, limit, &class),
            "drag",
        );
        same(
            hover::coast_friction(&class, speed.abs(), control, friction, &p),
            source::coast_friction(&class, speed.abs(), control, friction, &p),
            "friction",
        );
        let axis = AxisStep {
            speed,
            wanted: if i.is_multiple_of(5) {
                0.0
            } else {
                (rng.f32() - 0.5) * 32.0
            },
            limits: [class.veloc_forward, class.veloc_reverse],
            friction,
            shed: class.accel_brake,
            control,
            strafe: i.is_multiple_of(2),
            drive: rng.f32(),
        };
        same(
            hover::axis_speed(axis, &class, &p),
            source::axis_speed(
                axis.speed,
                axis.wanted,
                axis.limits[0],
                axis.limits[1],
                axis.friction,
                &class,
                axis.shed,
                axis.control,
                axis.strafe,
                axis.drive,
                &p,
            ),
            "axis",
        );
        let drive = (rng.f32() - 0.25) * 2.0;
        same(
            class.omega_blend(drive),
            source::omega_blend(&class, drive),
            "omega blend",
        );
        let raw = regia_phys_core::linalg::Vec3::new(
            speed,
            if i.is_multiple_of(3) { f32::INFINITY } else { -0.0 },
            if i.is_multiple_of(5) { f32::NAN } else { speed },
        );
        let (finite, reset) = hover::finite_velocity(raw);
        for (got, original) in finite.to_array().into_iter().zip(raw.to_array()) {
            same(
                got,
                if original.is_finite() { original } else { 0.0 },
                "finite velocity",
            );
        }
        assert_eq!(reset, raw.to_array().iter().any(|v| !v.is_finite()));
        let clearance = (rng.f32() - 0.25) * 16.0;
        same(
            hover::GroundHit {
                fall: speed,
                terrain: clearance,
            }
            .speed(),
            source::ground_speed(speed, clearance),
            "closing speed",
        );
        same(
            hover::jet_accel(&class, clearance, &p),
            source::jet_accel(&class, clearance, &p),
            "jet",
        );
        same(
            class.omega_at(speed.abs()),
            source::omega_at(&class, speed.abs()),
            "omega",
        );
        same(
            hover::spring_accel(p.hover_omega, clearance, p.hover_zeta, speed, None),
            p.hover_omega * clearance - p.hover_zeta * speed,
            "unbiased spring",
        );
        same(
            hover::spring_accel(p.hover_omega, clearance, p.hover_zeta, speed, Some(p.gravity)),
            p.gravity + p.hover_omega * clearance - p.hover_zeta * speed,
            "biased spring",
        );
        let expected = p.gravity + (p.hover_omega * p.hover_omega) * (class.altitude - clearance)
            - (2.0 * p.hover_zeta * p.hover_omega) * speed;
        same(
            hover::ground_spring(
                clearance,
                speed,
                class.altitude,
                p.hover_omega,
                p.hover_zeta,
                p.gravity,
            ),
            expected,
            "spring",
        );
    }
}
