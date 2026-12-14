// SPDX-License-Identifier: MPL-2.0
//! Run-time tests (spec 141 § 4, § 14; ADR-10994) on a synthetic plant: the exact step, tick
//! accounting and interpolation, T0's impulse ring-down, the slot budgets, the zero world
//! displacement field and `config/foliage.ron`. The physical bars on cooked plants (storm hour,
//! T0 versus T1 under a gust front, ground waves) are in
//! `regia_asset_pipeline/tests/plant_dynamics_runtime.rs`; the GPU mirror is in
//! `tests/foliage_dynamics.rs`.

use std::collections::BTreeSet;

use super::config::{
    FoliageConfig, FoliageConfigError, FoliageTierBudget, check_foliage_config, default_tier,
};
use super::runtime::*;
use super::t0::*;
use super::tiers::*;
use super::*;

/// A vertical chain of four bones (0.5 m each) with eight synthetic modes and four samples.
pub(crate) fn chain_model() -> PlantDynamics {
    let nb = 4usize;
    let nk = 8usize;
    let (a0, _) = perpendicular_axes([0.0, 1.0, 0.0]);
    let bones = (0..nb)
        .map(|b| {
            let y0 = 0.5 * b as f32;
            PlantBone {
                parent: if b == 0 { NO_PARENT } else { (b - 1) as u16 },
                pivot: [0.0, y0, 0.0],
                tip: [0.0, y0 + 0.5, 0.0],
                axis0: a0.map(|c| c as f32),
                radius_m: 0.03,
                capsule_radius_m: 0.08,
                mass_kg: 1.5 - 0.3 * b as f32,
                stiffness: 400.0,
                drag_area_m2: 0.1 + 0.05 * b as f32,
                center_of_pressure: [0.0, y0 + 0.25, 0.0],
                section_modulus_m3: 2e-5,
                sample: b as u8,
                depth: b as u8,
            }
        })
        .collect();
    let modes = (0..nk)
        .map(|k| PlantMode {
            omega: std::f32::consts::TAU * (0.8 + 1.3 * k as f32),
            zeta: 0.05 + 0.01 * k as f32,
            participation: [0.3 / (k + 1) as f32, 0.0, 0.2 / (k + 1) as f32],
        })
        .collect();
    let mut angle_shapes = Vec::new();
    let mut displacement_shapes = Vec::new();
    for k in 0..nk {
        for b in 0..nb {
            let x = ((k + 1) * (b + 1)) as f32 * 0.4;
            let phi = [0.3 * x.sin() / (k + 1) as f32, 0.1 * x.cos() / (k + 1) as f32];
            angle_shapes.push(phi);
            let h = 0.5 * (b + 1) as f32;
            displacement_shapes.push([h * phi[0], 0.0, h * phi[1]]);
        }
    }
    let wind_projections = (0..nk)
        .flat_map(|k| (0..nb).map(move |s| (k, s)))
        .map(|(k, s)| displacement_shapes[k * nb + s])
        .collect();
    PlantDynamics {
        preset: "shrub".into(),
        params: PlantRuntimeParams {
            drag_coefficient: 0.8,
            reconfiguration_exponent: -0.6,
            leaf_width_m: 0.04,
            alpha_max_rad: 1.2,
            modulus_of_rupture_pa: 4.0e7,
            breakable: false,
        },
        bones,
        total_mass_kg: 4.2,
        cylinder: PlantCylinder {
            base: [0.0; 3],
            radius: 0.5,
            height: 2.0,
        },
        sample_points: (0..nb).map(|s| [0.0, 0.5 * s as f32 + 0.25, 0.0]).collect(),
        modes,
        angle_shapes,
        displacement_shapes,
        wind_projections,
        residual: vec![[[1e-4, 0.0, 0.0], [0.0, 0.0, 1e-4]]; nb * nb],
        cluster_groups: ClusterGroupBounds::default(),
        binding: (0..nb)
            .map(|b| VertexBinding {
                bone: b as u16,
                parent_weight: if b == 0 { 0 } else { 96 },
            })
            .collect(),
    }
}

const DT: f32 = 1.0 / 60.0;

#[test]
fn review_t0_linearization_matches_the_drag_derivative() {
    let sp = SpeciesTable::new(&chain_model(), DT, 4);
    let stats = T0Statistics {
        sample_mean: [[12.0, 0.0, 3.0]; MAX_WIND_SAMPLES],
        sample_profile: [1.0; MAX_WIND_SAMPLES],
        turbulence_intensity: 0.2,
    };
    let modes = t0_modes(&sp, &stats);
    for (k, mode) in modes.iter().enumerate() {
        // Independently differentiate the physical drag about the mean. Moving the plant at
        // qdot changes relative wind by -W*qdot; -df/dqdot is the aerodynamic damping.
        let generalized_drag = |qd: f64| {
            (0..sp.samples)
                .map(|s| {
                    let w = sp.wind_projections[k * sp.samples + s].map(f64::from);
                    let u = stats.sample_mean[s].map(f64::from);
                    let relative = [u[0] - w[0] * qd, u[1] - w[1] * qd, u[2] - w[2] * qd];
                    let speed = relative.iter().map(|v| v * v).sum::<f64>().sqrt();
                    let drag_scale =
                        f64::from(sp.sample_drag[s]) * speed.powf(1.0 + f64::from(sp.reconfiguration));
                    drag_scale * w.iter().zip(relative).map(|(w, r)| w * r).sum::<f64>()
                })
                .sum::<f64>()
        };
        let h = 1e-3;
        let damping = -(generalized_drag(h) - generalized_drag(-h)) / (2.0 * h);
        let expected_zeta = f64::from(sp.zeta[k]) + damping / (2.0 * f64::from(sp.omega[k]));
        assert!(expected_zeta < 0.95, "fixture stays below the oscillator clamp");
        assert!(
            (mode.osc.zeta - expected_zeta).abs() < 1e-8,
            "mode {k}: T0 damping {} differs from drag derivative {expected_zeta}",
            mode.osc.zeta
        );
    }
}

#[test]
fn review_t0_turbulence_gain_matches_wind_speed_derivative() {
    let sp = SpeciesTable::new(&chain_model(), DT, 4);
    let stats = T0Statistics {
        sample_mean: [[12.0, 0.0, 3.0]; MAX_WIND_SAMPLES],
        sample_profile: [1.0; MAX_WIND_SAMPLES],
        turbulence_intensity: 0.2,
    };
    let modes = t0_modes(&sp, &stats);
    let ratios = [0.55f64, 0.8, 1.0, 1.25, 1.7];
    let speed_ref = (12.0f64 * 12.0 + 3.0 * 3.0).sqrt();
    let sigma = f64::from(stats.turbulence_intensity) * speed_ref;
    for (k, mode) in modes.iter().enumerate() {
        // Independently differentiate the physical generalized drag with respect to a longitudinal
        // wind-speed fluctuation along the mean wind direction.
        let generalized_drag = |du: f64| {
            (0..sp.samples)
                .map(|s| {
                    let w = sp.wind_projections[k * sp.samples + s].map(f64::from);
                    let u0 = stats.sample_mean[s].map(f64::from);
                    let mag0 = u0.iter().map(|v| v * v).sum::<f64>().sqrt();
                    let u = u0.map(|c| c * (1.0 + du / mag0));
                    let mag = u.iter().map(|v| v * v).sum::<f64>().sqrt();
                    let drag_scale =
                        f64::from(sp.sample_drag[s]) * mag.powf(1.0 + f64::from(sp.reconfiguration));
                    drag_scale * w.iter().zip(u).map(|(w, c)| w * c).sum::<f64>()
                })
                .sum::<f64>()
        };
        let h = 1e-4;
        let expected_gain_u = (generalized_drag(h) - generalized_drag(-h)) / (2.0 * h);
        let omega = f64::from(sp.omega[k]);
        for j in 0..T0_FREQUENCIES {
            let wj = omega * ratios[j];
            let lo = if j == 0 {
                0.4
            } else {
                0.5 * (ratios[j - 1] + ratios[j])
            };
            let hi = if j + 1 == T0_FREQUENCIES {
                2.2
            } else {
                0.5 * (ratios[j] + ratios[j + 1])
            };
            let df = omega * (hi - lo) / std::f64::consts::TAU;
            let f = wj / std::f64::consts::TAU;
            let l = 50.0 / speed_ref;
            let su = sigma * sigma * 4.0 * l / (1.0 + 6.0 * f * l).powf(5.0 / 3.0);
            let expected_amp = (2.0 * su * df).sqrt() * expected_gain_u.abs() * mode.osc.gain(wj);
            assert!(expected_amp > 1e-6, "mode {k} bin {j} must excite turbulence");
            assert!(
                (mode.amp_j[j] - expected_amp).abs() <= 1e-6 * expected_amp,
                "mode {k} bin {j}: amp_j {} differs from wind-speed derivative {expected_amp}",
                mode.amp_j[j]
            );
        }
    }
}

#[test]
fn review_t0_oscillator_critical_and_overdamped_closed_forms() {
    let omega = std::f64::consts::TAU * 0.8;
    for zeta in [1.0, 1.6, 2.0] {
        let osc = Oscillator::new(omega, zeta);
        assert!(
            (osc.zeta - zeta).abs() < 1e-12,
            "zeta {zeta} must not be clamped: got {}",
            osc.zeta
        );
        let (t, q0, qd0) = (0.35, 0.3, -0.2);
        let zoh = zoh_transition(omega, zeta, t);
        assert!(
            (osc.step(t) - f64::from(zoh.b[0])).abs() < 1e-6,
            "zeta {zeta}: step {} vs zoh {}",
            osc.step(t),
            zoh.b[0]
        );
        assert!(
            (osc.impulse(t) - f64::from(zoh.a[1])).abs() < 1e-6,
            "zeta {zeta}: impulse {} vs zoh {}",
            osc.impulse(t),
            zoh.a[1]
        );
        let want_free = f64::from(zoh.a[0]) * q0 + f64::from(zoh.a[1]) * qd0;
        assert!(
            (osc.free(t, q0, qd0) - want_free).abs() < 1e-6,
            "zeta {zeta}: free {} vs zoh {want_free}",
            osc.free(t, q0, qd0)
        );
        // Ramp derivative equals step response.
        let h = 1e-5;
        let dramp = (osc.ramp(t + h) - osc.ramp(t - h)) / (2.0 * h);
        assert!(
            (dramp - osc.step(t)).abs() < 1e-5,
            "zeta {zeta}: d(ramp)/dt {dramp} vs step {}",
            osc.step(t)
        );
        // Exponential response satisfies the ODE for generic and resonant decay rates.
        let resonant = if zeta > 1.0 {
            omega / (zeta + (zeta * zeta - 1.0).sqrt())
        } else {
            omega
        };
        for lambda in [0.7, resonant, 12.0] {
            let qm = osc.exponential(t - h, lambda);
            let q = osc.exponential(t, lambda);
            let qp = osc.exponential(t + h, lambda);
            let qd = (qp - qm) / (2.0 * h);
            let qdd = (qp - 2.0 * q + qm) / (h * h);
            let lhs = qdd + 2.0 * zeta * omega * qd + omega * omega * q;
            let rhs = (-lambda * t).exp();
            assert!(
                (lhs - rhs).abs() < 1e-4,
                "zeta {zeta} lambda {lambda}: ODE residual lhs {lhs} vs rhs {rhs}"
            );
        }
        assert!(osc.gust(0.8, 0.2, 1.0).is_finite());
    }
    // Large omega*t overdamped stability: no overflow or NaN.
    let stiff = Oscillator::new(3141.0, 2.0);
    for val in [
        stiff.step(0.25),
        stiff.impulse(0.25),
        stiff.ramp(0.25),
        stiff.exponential(0.25, 1.0),
        stiff.free(0.25, 0.3, -0.2),
        stiff.gust(0.5, 0.1, 0.4),
    ] {
        assert!(
            val.is_finite(),
            "large omega*t closed form must stay finite: {val}"
        );
    }
}

#[test]
fn review_overdamped_zoh_remains_finite_at_large_omega_dt() {
    // These are the same high-frequency/long-tick stability inputs used below, with an
    // over-damped oscillator. Both characteristic roots are negative, so the exact homogeneous
    // response decays and the held-force equilibrium is 1/omega^2.
    let omega = 3141.0;
    let transition = zoh_transition(omega, 2.0, 0.25);
    assert!(
        transition.a.iter().chain(&transition.b).all(|v| v.is_finite()),
        "the stable exact transition must be finite: {transition:?}"
    );
    assert!(transition.a.iter().all(|v| v.abs() < 1e-20));
    assert!((f64::from(transition.b[0]) - 1.0 / (omega * omega)).abs() < 1e-13);
}

#[test]
fn review_t0_handoff_keeps_the_cooked_overdamped_response() {
    // Cooked files accept damping ratios through 2.0. A T0 handoff must decay with the same
    // oscillator as T1, including critically damped and over-damped modes (spec 141 § 4.5).
    for zeta in [1.0, 1.6] {
        let mut model = chain_model();
        model.modes[0].zeta = zeta;
        let sp = SpeciesTable::new(&model, DT, 1);
        let stats = T0Statistics::default();
        let modes = t0_modes(&sp, &stats);
        let root = [0.0; 3];
        let event = T0Event::Handoff {
            tick: 0,
            plant: plant_key(root),
            root,
            q: [0.3, 0.0, 0.0, 0.0],
            qd: [-0.2, 0.0, 0.0, 0.0],
        };
        let got = t0_modal(&sp, &modes, &stats, root, &[event], 0.5, 60.0)[0];
        let transition = zoh_transition(f64::from(sp.omega[0]), f64::from(zeta), 0.5);
        let expected =
            f64::from(transition.a[0]) * f64::from(0.3f32) + f64::from(transition.a[1]) * f64::from(-0.2f32);
        assert!(
            (got - expected).abs() < 1e-6,
            "zeta {zeta}: T0 handoff {got} must match the cooked T1 decay {expected}"
        );
    }
}

#[test]
fn zoh_step_matches_analytic() {
    // One step from (q0, qd0) under a held force f equals the analytic damped response.
    for &(omega, zeta) in &[
        (2.0f64, 0.05f64),
        (31.4, 0.15),
        (120.0, 0.8),
        (5.0, 1.0),
        (7.0, 1.6),
    ] {
        for &dt in &[1.0f64 / 60.0, 1.0 / 30.0, 0.25] {
            let t = zoh_transition(omega, zeta, dt);
            let (q0, qd0, f) = (0.3f64, -1.2f64, 4.0f64);
            let got_q = f64::from(t.a[0]) * q0 + f64::from(t.a[1]) * qd0 + f64::from(t.b[0]) * f;
            let got_qd = f64::from(t.a[2]) * q0 + f64::from(t.a[3]) * qd0 + f64::from(t.b[1]) * f;
            // Analytic: x = q − f/ω² is a free response from (q0 − f/ω², qd0).
            let qs = f / (omega * omega);
            let (x0, v0) = (q0 - qs, qd0);
            let wz = zeta * omega;
            let e = (-wz * dt).exp();
            let (x, v) = if zeta < 1.0 - 1e-9 {
                let wd = omega * (1.0 - zeta * zeta).sqrt();
                let (s, c) = (wd * dt).sin_cos();
                let x = e * (x0 * c + (v0 + wz * x0) / wd * s);
                let v = e * (v0 * c - (omega * omega * x0 + wz * v0) / wd * s);
                (x, v)
            } else if zeta > 1.0 + 1e-9 {
                // Over-damped: the two real roots.
                let r = omega * (zeta * zeta - 1.0).sqrt();
                let (l1, l2) = (-wz + r, -wz - r);
                let c2 = (v0 - l1 * x0) / (l2 - l1);
                let c1 = x0 - c2;
                (
                    c1 * (l1 * dt).exp() + c2 * (l2 * dt).exp(),
                    c1 * l1 * (l1 * dt).exp() + c2 * l2 * (l2 * dt).exp(),
                )
            } else {
                let b = v0 + omega * x0;
                (e * (x0 + b * dt), e * (v0 - omega * b * dt))
            };
            let (want_q, want_qd) = (x + qs, v);
            let scale_q = want_q.abs().max(1e-3);
            let scale_qd = want_qd.abs().max(1e-3);
            assert!(
                ((got_q - want_q) / scale_q).abs() < 1e-6 && ((got_qd - want_qd) / scale_qd).abs() < 1e-6,
                "omega {omega} zeta {zeta} dt {dt}: q {got_q} vs {want_q}, qd {got_qd} vs {want_qd}"
            );
        }
    }
    // Unconditionally stable: a 9 Hz mode at 60 Hz and a 500 Hz mode at 4 Hz both decay.
    for &(omega, dt) in &[(std::f64::consts::TAU * 9.0, 1.0 / 60.0), (3141.0, 0.25)] {
        let t = zoh_transition(omega, 0.05, dt);
        let mut s = [1.0f32, 0.0];
        for _ in 0..10_000 {
            s = [t.a[0] * s[0] + t.a[1] * s[1], t.a[2] * s[0] + t.a[3] * s[1]];
        }
        assert!(s[0].abs() < 1e-3 && s[0].is_finite(), "omega {omega}: {s:?}");
    }
}

#[test]
fn tick_clock_integrates_at_most_four_and_counts_the_rest() {
    let mut c = TickClock::default();
    assert_eq!(c.advance(100), 1);
    assert_eq!(c.advance(101), 1);
    assert_eq!(c.advance(101), 0);
    assert_eq!(c.advance(104), 3);
    assert_eq!(c.advance(114), 4);
    assert_eq!(c.dropped_ticks, 6);
    assert_eq!(c.advance(90), 0, "a clock that went backwards integrates nothing");
    assert_eq!(c.integrated_ticks, 9);
}

#[test]
fn tick_interpolation_is_continuous() {
    let model = chain_model();
    let sp = SpeciesTable::new(&model, DT, 16);
    let mut bank = ModalBank::new(vec![sp.clone()], vec![0]);
    let input = PlantInput::uniform([9.0, 0.0, 3.0], 0.0);
    let rest_tip = [0.0f32, 2.0, 0.0];
    let mut last_end: Option<[f32; 3]> = None;
    let mut moved = 0.0f32;
    for tick in 0..240 {
        bank.step(&[input], &[]);
        let prev = bone_transforms(&sp, &bank.q(0, true), &bank.forces(0, true), &RootFrame::IDENTITY);
        let cur = bone_transforms(
            &sp,
            &bank.q(0, false),
            &bank.forces(0, false),
            &RootFrame::IDENTITY,
        );
        let path: Vec<[f32; 3]> = (0..=10)
            .map(|j| interpolate_vertex(&sp, &prev, &cur, 3, 96, rest_tip, j as f32 / 10.0))
            .collect();
        // Gap-free: this tick's path starts where the last one ended.
        if let Some(end) = last_end {
            let gap = (0..3).map(|c| (path[0][c] - end[c]).abs()).fold(0.0f32, f32::max);
            assert!(gap <= 1e-6, "tick {tick}: gap {gap}");
        }
        // Monotone: the distance from the tick's start grows with the fraction.
        let mut last_d = -1.0f32;
        for p in &path {
            let d = (0..3).map(|c| (p[c] - path[0][c]).powi(2)).sum::<f32>().sqrt();
            assert!(d >= last_d - 1e-7, "tick {tick}: not monotone ({d} < {last_d})");
            last_d = d;
        }
        moved += last_d;
        last_end = path.last().copied();
        // The bone path agrees with the bone transforms at both ends.
        let a = deform_vertex(&sp, &prev, 3, 96, rest_tip);
        let b = deform_vertex(&sp, &cur, 3, 96, rest_tip);
        assert_eq!(path[0], a);
        assert!((0..3).all(|c| (path[10][c] - b[c]).abs() <= 1e-6));
    }
    assert!(moved > 0.05, "the wind should move the tip ({moved} m of path)");
}

#[test]
fn bone_transforms_keep_lengths_and_match_the_f64_pose() {
    let model = chain_model();
    let sp = SpeciesTable::new(&model, DT, 16);
    let q: Vec<f32> = (0..8).map(|k| 0.4 / (k + 1) as f32).collect();
    let forces = [[3.0, 0.0, 1.0]; 4];
    let xf = bone_transforms(&sp, &q, &forces, &RootFrame::IDENTITY);
    let qd: Vec<f64> = q.iter().map(|v| f64::from(*v)).collect();
    let fd: Vec<[f64; 3]> = forces.iter().map(|f| f.map(f64::from)).collect();
    let poses = model.pose(&model.bone_angles(&qd, &fd), true);
    for b in 0..4 {
        let tip = transform_point(&xf[b], sp.rest_pivot[b], sp.tips[b]);
        let want = poses[b].transform(model.bones[b].tip.map(f64::from));
        for c in 0..3 {
            assert!(
                (f64::from(tip[c]) - want[c]).abs() < 1e-5,
                "bone {b}: {tip:?} vs {want:?}"
            );
        }
        let len = (0..3)
            .map(|c| (tip[c] - xf[b].pivot[c]).powi(2))
            .sum::<f32>()
            .sqrt();
        assert!((len - 0.5).abs() < 1e-5, "bone {b} length {len}");
    }
}

#[test]
fn t0_impulse_rings_down() {
    let model = chain_model();
    let sp = SpeciesTable::new(&model, DT, 16);
    let stats = T0Statistics::default();
    let modes = t0_modes(&sp, &stats);
    let root = [10.0f32, 0.0, 20.0];
    let mut ring = T0EventRing::default();
    ring.push_at(
        root[0],
        root[2],
        T0Event::Impulse {
            tick: 60,
            position: root,
            radius_m: 2.0,
            impulse: [40.0, 0.0, 0.0],
        },
        60,
        60.0,
    );
    let events = ring.events_at(root[0], root[2]);
    assert_eq!(events.len(), 1);
    let tip = |q: &[f64; T0_MAX_MODES]| -> f64 {
        (0..modes.len())
            .map(|k| f64::from(sp.displacement_shapes[k * sp.bones + 3][0]) * q[k])
            .sum()
    };
    let series: Vec<f64> = (0..1200)
        .map(|n| {
            tip(&t0_modal(
                &sp,
                &modes,
                &stats,
                root,
                events,
                n as f64 / 60.0,
                60.0,
            ))
        })
        .collect();
    assert!(
        series[..60].iter().all(|v| *v == 0.0),
        "nothing before the impulse"
    );
    let peak = series.iter().fold(0.0f64, |a, v| a.max(v.abs()));
    assert!(peak > 1e-3, "visible response (peak {peak} m)");
    // Zero crossings while the swing is above 5 % of the peak: the half-waves (runs of one sign)
    // whose own extremum passes 5 % of the peak, less one.
    let mut half_waves = Vec::new();
    let mut run_max = 0.0f64;
    let mut sign = 0.0f64;
    for v in &series[61..] {
        if *v == 0.0 {
            continue;
        }
        if v.signum() != sign {
            if sign != 0.0 {
                half_waves.push(run_max);
            }
            sign = v.signum();
            run_max = 0.0;
        }
        run_max = run_max.max(v.abs());
    }
    half_waves.push(run_max);
    let big = half_waves.iter().take_while(|m| **m > 0.05 * peak).count();
    let crossings = big.saturating_sub(1);
    assert!(
        crossings >= 3,
        "ring-down: {crossings} zero crossings above 5 % of peak {peak}"
    );
    let tail = series[1100..].iter().fold(0.0f64, |a, v| a.max(v.abs()));
    assert!(tail < 0.2 * peak, "it rings down ({tail} vs peak {peak})");
    // A plant outside the radius does not react.
    let far = [14.0f32, 0.0, 20.0];
    let q = t0_modal(
        &sp,
        &modes,
        &stats,
        far,
        ring.events_at(far[0], far[2]),
        2.0,
        60.0,
    );
    assert!(q.iter().all(|v| *v == 0.0));
}

#[test]
fn t0_handoff_continues_the_t1_decay() {
    // A demoted plant's T0 hand-off continues its T1 free decay (spec 141 § 8.4).
    let model = chain_model();
    let mut sp = SpeciesTable::new(&model, DT, 4);
    // No drag: the free decay of the structure alone (in calm air drag still damps a moving plant).
    sp.sample_drag = vec![0.0; sp.samples];
    sp.bone_drag = vec![0.0; sp.bones];
    let mut bank = ModalBank::new(vec![sp.clone()], vec![0]);
    let q0 = [0.2f32, -0.1, 0.05, 0.02];
    bank.set_plant_state(0, &q0, &[0.0; 4]);
    let stats = T0Statistics::default();
    let mut modes = t0_modes(&sp, &stats);
    // Without drag T0's oscillators are the bank's modes exactly.
    for (k, m) in modes.iter_mut().enumerate() {
        m.osc = Oscillator::new(f64::from(sp.omega[k]), f64::from(sp.zeta[k]));
    }
    let root = [0.0f32; 3];
    let ev = [T0Event::Handoff {
        tick: 0,
        plant: plant_key(root),
        root,
        q: q0,
        qd: [0.0; 4],
    }];
    for n in 1..=120 {
        bank.step(&[], &[]);
        let t0 = t0_modal(&sp, &modes, &stats, root, &ev, n as f64 / 60.0, 60.0);
        for (k, t0k) in t0.iter().enumerate() {
            let t1 = f64::from(bank.mode_state(0, k, false)[0]);
            assert!((t1 - t0k).abs() < 2e-5, "tick {n} mode {k}: T1 {t1} T0 {t0k}");
        }
    }
}

#[test]
fn t0_handoff_in_wind_is_the_deviation_from_the_stationary_response() {
    // Under mean wind T0's stationary response has a nonzero mean deflection. A hand-off holds
    // the T1 state minus that response, so T0 at the hand-off tick draws the T1 coordinate; one
    // built from the absolute T1 coordinate draws the mean deflection on top of it.
    let model = chain_model();
    let sp = SpeciesTable::new(&model, DT, 4);
    let mut stats = T0Statistics {
        turbulence_intensity: 0.0,
        ..T0Statistics::default()
    };
    for s in 0..sp.samples.min(MAX_WIND_SAMPLES) {
        stats.sample_mean[s] = [12.0, 0.0, 3.0];
        stats.sample_profile[s] = 1.0;
    }
    let modes = t0_modes(&sp, &stats);
    assert!(
        modes.iter().any(|m| m.mean_q.abs() > 1e-4),
        "the fixture's wind deflects the plant"
    );
    let root = [3.0f32, 0.0, -2.0];
    let hz = 60.0;
    let tick = 90u64;
    let t = tick as f64 / f64::from(hz);
    let stationary = t0_modal(&sp, &modes, &stats, root, &[], t, hz);
    let q_t1 = [0.2f32, -0.1, 0.05, 0.02];
    let handoff = |q: [f32; T0_MAX_MODES]| T0Event::Handoff {
        tick,
        plant: plant_key(root),
        root,
        q,
        qd: [0.0; T0_MAX_MODES],
    };
    let mut deviation = [0.0f32; T0_MAX_MODES];
    for (k, d) in deviation.iter_mut().enumerate().take(modes.len()) {
        *d = (f64::from(q_t1[k]) - stationary[k]) as f32;
    }
    let drawn = t0_modal(&sp, &modes, &stats, root, &[handoff(deviation)], t, hz);
    for (k, (d, q)) in drawn.iter().zip(q_t1).enumerate().take(modes.len()) {
        let err = (d - f64::from(q)).abs();
        assert!(err < 1e-5, "mode {k}: T0 draws {d} for T1 {q}");
    }
    let mut absolute = [0.0f32; T0_MAX_MODES];
    absolute[..modes.len()].copy_from_slice(&q_t1[..modes.len()]);
    let doubled = t0_modal(&sp, &modes, &stats, root, &[handoff(absolute)], t, hz);
    let gap = doubled
        .iter()
        .zip(q_t1)
        .take(modes.len())
        .map(|(d, q)| (d - f64::from(q)).abs())
        .fold(0.0, f64::max);
    assert!(
        gap > 1e-4,
        "an absolute-coordinate hand-off must be distinguishable here (gap {gap})"
    );
}

#[test]
fn budgets_overflow_counted() {
    let budget = FoliageTierBudget {
        t1_plants: 3,
        bones: 40,
        ..default_tier("steam_deck").expect("deck row")
    };
    let c = |key: u64, species: u32, contact: bool, screen: f32, dist: f32| TierCandidate {
        key,
        species,
        bones: 10,
        contact,
        priority: 0.0,
        screen_size: screen,
        distance_m: dist,
        t0_only: false,
    };
    let cands = vec![
        c(1, 2, false, 0.1, 50.0),
        c(2, 0, false, 0.5, 10.0),
        c(3, 1, true, 0.01, 90.0), // contact: top priority even though small and far
        c(4, 0, false, 0.4, 12.0),
        c(5, 1, false, 0.9, 500.0), // beyond the T1 distance: T0, not overflow
        TierCandidate {
            t0_only: true,
            ..c(6, 0, false, 1.0, 1.0)
        },
    ];
    let prev: BTreeSet<u64> = [1u64, 4].into_iter().collect();
    let a = assign_tiers(&cands, &budget, 120.0, &prev);
    let keys: Vec<u64> = a.t1.iter().map(|&i| cands[i].key).collect();
    // Contact, then screen size: 3, 2, 4; sorted by species then key for the dispatch.
    assert_eq!(keys, vec![2, 4, 3]);
    assert!(
        a.t1.windows(2)
            .all(|w| cands[w[0]].species <= cands[w[1]].species)
    );
    assert_eq!(a.overflow_t1, 1, "plant 1 wanted T1 and found no slot");
    let promoted: Vec<u64> = a.promoted.iter().map(|&i| cands[i].key).collect();
    let demoted: Vec<u64> = a.demoted.iter().map(|&i| cands[i].key).collect();
    assert_eq!(promoted, vec![2, 3]);
    assert_eq!(demoted, vec![1]);
    let mut state = FoliageDynamicsState::default();
    state.record_assignment(&a);
    assert_eq!(
        (state.counts.t1, state.counts.t0, state.counts.overflow_t1),
        (3, 3, 1)
    );
    // The bone budget binds too: 40 bones, 30-bone plants, one fits.
    let big: Vec<TierCandidate> = (0..4)
        .map(|k| TierCandidate {
            bones: 30,
            ..c(10 + k, 0, false, 1.0 - k as f32 * 0.1, 5.0)
        })
        .collect();
    let b = assign_tiers(&big, &budget, 120.0, &BTreeSet::new());
    assert_eq!((b.t1.len(), b.overflow_t1), (1, 3));
}

#[test]
fn zero_field_changes_nothing() {
    // The zero world displacement field gives the same bits as no field at all, for the modal
    // state, the sample forces and the posed bones.
    let model = chain_model();
    let sp = SpeciesTable::new(&model, DT, 16);
    let mut plain = ModalBank::new(vec![sp.clone()], vec![0, 0]);
    let mut zero = ModalBank::new(vec![sp.clone()], vec![0, 0]);
    let field = ZeroDisplacement;
    for tick in 0..600u64 {
        let wind = PlantInput::uniform([6.0 + (tick as f32 * 0.05).sin() * 3.0, 0.2, 1.0], 0.15);
        plain.step(&[wind, wind], &[]);
        let with: Vec<PlantInput> = [[0.0f32, 0.0], [30.0, -4.0]]
            .iter()
            .map(|p| wind.with_ground(&field.ground_motion(p[0], p[1], tick as f64)))
            .collect();
        zero.step(&with, &[]);
        assert_eq!(plain.raw_state(false), zero.raw_state(false), "tick {tick}");
        for (i, w) in with.iter().enumerate() {
            assert_eq!(plain.forces(i, false), zero.forces(i, false));
            let a = bone_transforms(
                &sp,
                &plain.q(i, false),
                &plain.forces(i, false),
                &RootFrame::IDENTITY,
            );
            let b = bone_transforms(&sp, &zero.q(i, false), &zero.forces(i, false), &w.root);
            assert_eq!(a, b);
        }
    }
    assert!(
        plain.raw_state(false).iter().any(|s| s[0] != 0.0),
        "the wind moved the plants"
    );
}

#[test]
fn ground_motion_rides_and_tilts_the_root() {
    let model = chain_model();
    let sp = SpeciesTable::new(&model, DT, 16);
    let g = GroundMotion {
        displacement: [0.0, 0.3, 0.0],
        slope: [0.2, 0.0],
        acceleration: [3.0, 4.0, 0.0],
    };
    let root = g.root_frame();
    let xf = bone_transforms(&sp, &[0.0; 8], &[[0.0; 3]; 4], &root);
    assert!(
        (xf[0].pivot[1] - 0.3).abs() < 1e-6,
        "the root rides the displacement"
    );
    // The trunk leans with the displaced normal (−0.2, 1, 0) normalized.
    let tip = transform_point(&xf[3], sp.rest_pivot[3], sp.tips[3]);
    let n = normalize3([-0.2, 1.0, 0.0]);
    let want = [2.0 * n[0], 0.3 + 2.0 * n[1], 2.0 * n[2]];
    for c in 0..3 {
        assert!((tip[c] - want[c]).abs() < 1e-5, "{tip:?} vs {want:?}");
    }
    // The ground acceleration drives the modes through −Γ · a_g.
    let mut bank = ModalBank::new(vec![sp.clone()], vec![0]);
    bank.step(&[PlantInput::default().with_ground(&g)], &[]);
    let qd0 = bank.mode_state(0, 0, false)[1];
    let g0 = sp.participation[0];
    let want = sp.transitions[0].b[1] * -(g0[0] * 3.0 + g0[1] * 4.0 + g0[2] * 0.0);
    assert!(want != 0.0);
    assert!((qd0 - want).abs() <= 1e-7, "{qd0} vs {want}");
}

#[test]
fn point_forces_and_flutter() {
    let model = chain_model();
    let sp = SpeciesTable::new(&model, DT, 16);
    assert_eq!(sp.nearest_bone([0.05, 1.7, 0.0]), 3);
    let mut bank = ModalBank::new(vec![sp.clone()], vec![0, 0]);
    let push = PointForce {
        plant: 1,
        bone: 3,
        force: [50.0, 0.0, 0.0],
    };
    let wind = PlantInput::uniform([4.0, 0.0, 0.0], 0.1);
    bank.step(&[wind, wind], &[push]);
    assert!(bank.mode_state(1, 0, false)[1] != bank.mode_state(0, 0, false)[1]);
    // Flutter: St |u| / w = 0.2 · 4 / 0.04 = 20 Hz, clamped to 14 Hz.
    let want = std::f32::consts::TAU * 14.0 * DT;
    assert!((bank.flutter_phase(0, false) - want).abs() < 1e-6);
    for _ in 0..1000 {
        bank.step(&[wind, wind], &[]);
    }
    let psi = bank.flutter_phase(0, false);
    assert!((0.0..std::f32::consts::TAU).contains(&psi));
}

#[test]
fn foliage_config_round_trips_and_refuses() {
    let def = FoliageConfig::default();
    let text = def.to_ron_string().expect("write");
    assert_eq!(FoliageConfig::from_ron_str(&text).expect("read"), def);
    assert_eq!(
        FoliageConfig::from_ron_str(&text).and_then(|c| c.to_ron_string()),
        Ok(text.clone())
    );
    // A partial file takes the defaults for the rest.
    let partial = "(format_version: 1, tier: Some(\"steam_deck\"), tiers: [(name: \"steam_deck\", t1_plants: 100, \
                   t1_modes: 4, bones: 800, t2_plants: 8, pushers: 4, grass_blades: 1000, trample_texels: 128, \
                   trample_texel_m: 0.25, wind_volume: (32, 8, 32), wind_cell_m: 4.0, wind_every_second_tick: true, \
                   gpu_ms: 0.5)])";
    let c = FoliageConfig::from_ron_str(partial).expect("partial");
    let mut state = FoliageDynamicsState::new("desktop_high", c);
    assert_eq!(state.tier(), "steam_deck");
    assert_eq!(state.budget().t1_plants, 100);
    state.config.tier = None;
    assert_eq!(state.budget().t1_plants, 65_536);
    for (bad, code) in [
        ("(format_version: 2)", "foliage_config_version"),
        ("(tier: None)", "foliage_config_invalid"),
        ("(format_version: 1, unknown: 3)", "foliage_config_invalid"),
        ("(format_version: 1, t0_modes: 9)", "foliage_config_invalid"),
        (
            "(format_version: 1, t1_distance_m: -1.0)",
            "foliage_config_invalid",
        ),
    ] {
        let e = FoliageConfig::from_ron_str(bad).expect_err(bad);
        assert_eq!(e.code(), code, "{bad}: {e}");
    }
    assert!(check_foliage_config(&text, 1).is_ok());
    assert_eq!(
        check_foliage_config(&text, 2),
        Err("no migrator from foliage.ron v2".into())
    );
    // A missing file is the defaults.
    let dir = regia_test_utils::unique_temp_dir("foliage-config-missing");
    assert_eq!(FoliageConfig::load(&dir), Ok(FoliageConfig::default()));
    assert!(matches!(
        FoliageConfig::from_ron_str("not ron"),
        Err(FoliageConfigError::NotAConfig(_))
    ));
}

#[test]
fn species_tables_pack_for_the_gpu() {
    let model = chain_model();
    let sp = SpeciesTable::new(&model, DT, 8);
    let words = gpu::pack_species_tables(&[sp.clone(), SpeciesTable::new(&model, DT, 4)]);
    assert_eq!(&words[..4], &[8, 4, 4, 8]);
    assert_eq!(words[16..20], [4, 4, 4, words[16 + 3]]);
    let mode_off = words[3] as usize;
    assert_eq!(f32::from_bits(words[mode_off * 4]), sp.transitions[0].a[0]);
    let bone_off = words[6] as usize;
    assert_eq!(words[bone_off * 4 + 3], u32::from(NO_PARENT));
}

#[test]
fn foliage_config_fingerprint_names_the_shape() {
    let f = super::config::foliage_config_schema_fingerprint();
    for field in [
        "format_version",
        "t1_distance_m",
        "trample_classes",
        "wind_volume",
        "bodies_max_kg",
        "max_rate_hz",
    ] {
        assert!(f.contains(field), "{field} in {f}");
    }
    // The `format-hashes.ron` row (`cargo xtask check-formats` hashes the same string).
    println!("foliage-config BLAKE3 {}", blake3::hash(f.as_bytes()).to_hex());
    assert!(super::config::foliage_config_migration_sources().is_empty());
}
