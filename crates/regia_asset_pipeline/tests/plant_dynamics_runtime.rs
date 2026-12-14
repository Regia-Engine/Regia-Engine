// SPDX-License-Identifier: MPL-2.0
//! Spec 141 § 14 run-time bars on cooked plants (ADR-10994): the storm hour, T0 against T1 under
//! a travelling gust front, and the ground wave of the shared world displacement field (base
//! excitation against a full-basis reference). The run time is `regia_render::foliage_dynamics`.

use regia_asset_pipeline::plant_dynamics::{
    ModalModel, PhysicalRig, PlantMeshInput, RigBranch, RigBranches, build_rig, cook_branches,
};
use regia_render::foliage_dynamics::runtime::{
    GroundMotion, ModalBank, PlantInput, RootFrame, SpeciesTable, WorldDisplacement, bone_transforms,
    displayed_angle, transform_point, zoh_transition,
};
use regia_render::foliage_dynamics::t0::{T0Event, T0Statistics, t0_modal, t0_modes};
use regia_render::foliage_dynamics::{FoliagePreset, PlantDynamics, foliage_preset};
use regia_scene::wind_field::{GustFront, WindField, mean_profile_factor};

const HZ: f32 = 60.0;
const DT: f32 = 1.0 / HZ;

/// The prototype's test tree (spec 141 § 15.3): a trunk of 8 bones (4 m), three laterals of 4
/// bones (1.5 m) from trunk joints 4, 6 and 8, tapering radii.
fn test_tree() -> RigBranches {
    let trunk: Vec<[f64; 3]> = (0..=8).map(|i| [0.0, 0.5 * i as f64, 0.0]).collect();
    let trunk_r: Vec<f64> = (0..=8).map(|i| 0.08 * (1.0 - i as f64 / 10.0)).collect();
    let mut branches = vec![RigBranch {
        points: trunk.clone(),
        radii: trunk_r,
        parent: None,
        level: None,
    }];
    for (k, j) in [4usize, 6, 8].into_iter().enumerate() {
        let ang = std::f64::consts::TAU * k as f64 / 3.0;
        let d = [ang.cos(), 0.8, ang.sin()];
        let l = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt();
        let d = d.map(|c| c / l);
        let base = trunk[j];
        let points: Vec<[f64; 3]> = (0..=4)
            .map(|i| [0, 1, 2].map(|c| base[c] + d[c] * 0.375 * i as f64))
            .collect();
        branches.push(RigBranch {
            radii: (0..=4).map(|i| 0.025 * (1.0 - i as f64 / 6.0)).collect(),
            points,
            parent: Some(0),
            level: None,
        });
    }
    RigBranches {
        branches,
        vertices: Vec::new(),
        fixed_joints: false,
    }
}

fn preset(name: &str) -> &'static FoliagePreset {
    foliage_preset(name).expect("preset")
}

fn cooked(preset_name: &str, modes: usize) -> PlantDynamics {
    cook_branches(&test_tree(), preset(preset_name), modes, 256).expect("cook")
}

/// The top trunk bone (the highest tip).
fn top_bone(model: &PlantDynamics) -> usize {
    (0..model.bones.len())
        .max_by(|&a, &b| model.bones[a].tip[1].total_cmp(&model.bones[b].tip[1]))
        .unwrap_or(0)
}

fn sample_input(field: &WindField, sp: &SpeciesTable, root: [f32; 3], tick: u64) -> PlantInput {
    let frame = field.frame(tick);
    let mut input = PlantInput::default();
    for s in 0..sp.samples {
        let p = sp.sample_points[s];
        let w = frame.sample([root[0] + p[0], root[1] + p[1], root[2] + p[2]]);
        let v = w.velocity;
        let speed = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
        let intensity = if speed > 0.1 { w.turbulence / speed } else { 0.0 };
        input.wind[s] = [v[0], v[1], v[2], intensity];
    }
    input
}

#[test]
fn storm_hour_is_stable() {
    // One simulated hour at 40 m/s with turbulence and a gust front every 90 s: no NaN, the
    // displayed angles stay within α_max, the modal energy stays bounded (no growth).
    // The test tree has no leaves (bark drag only); the `leafy` runs scale the drag area by 300, a
    // dense crown, which drives the joints toward α_max and loads the explicit aerodynamic damping.
    for (name, leafy) in [
        ("broadleaf_tree", false),
        ("shrub", false),
        ("conifer", false),
        ("broadleaf_tree", true),
        ("shrub", true),
    ] {
        let model = cooked(name, 16);
        let mut sp = SpeciesTable::new(&model, DT, 16);
        if leafy {
            for d in sp.sample_drag.iter_mut().chain(sp.bone_drag.iter_mut()) {
                *d *= 300.0;
            }
        }
        let name = if leafy {
            format!("{name} (leafy)")
        } else {
            name.to_owned()
        };
        let mut bank = ModalBank::new(vec![sp.clone()], vec![0]);
        let mut field = WindField::with_mean([40.0, 0.0]);
        field.gustiness = 0.6;
        field.seed = 0x5eed_0001;
        let root = [0.0f32, 0.0, 0.0];
        let alpha_max = sp.alpha_max;
        let mut worst_alpha = 0.0f32;
        let mut energy = [0.0f64; 2];
        let ticks = 216_000u64;
        for tick in 0..ticks {
            if tick % 5400 == 0 {
                field.gusts.retain(|g| tick.saturating_sub(g.spawn_tick) < 3_600);
                let pushed = field.push_gust(GustFront {
                    spawn_tick: tick,
                    origin_m: [-200.0, 0.0],
                    direction: [1.0, 0.0],
                    speed_m_per_s: 44.0,
                    strength_m_per_s: 25.0,
                    lateral_extent_m: 300.0,
                    rise_m: 15.0,
                    decay_m: 60.0,
                });
                assert!(pushed, "{name}: the front is in flight");
            }
            let input = sample_input(&field, &sp, root, tick);
            bank.step(&[input], &[]);
            let e: f64 = (0..sp.modes)
                .map(|k| {
                    let [q, qd] = bank.mode_state(0, k, false).map(f64::from);
                    let w = f64::from(sp.omega[k]);
                    0.5 * (qd * qd + w * w * q * q)
                })
                .sum();
            assert!(e.is_finite(), "{name}: non-finite energy at tick {tick}");
            let half = usize::from(tick >= ticks / 2);
            energy[half] = energy[half].max(e);
            if tick % 30 == 0 {
                let q = bank.q(0, false);
                let f = bank.forces(0, false);
                for b in 0..sp.bones {
                    let a = displayed_angle(&sp, b, &q, &f);
                    assert!(a.is_finite(), "{name}: NaN angle");
                    worst_alpha = worst_alpha.max(a);
                }
            }
        }
        println!(
            "{name}: storm hour {} ticks, max |alpha| {worst_alpha:.3} rad (alpha_max {alpha_max}), peak modal energy \
             first half {:.3e}, second half {:.3e}, resets {}",
            bank.ticks(),
            energy[0],
            energy[1],
            bank.resets()
        );
        assert_eq!(bank.resets(), 0, "{name}: a state went non-finite");
        assert!(
            worst_alpha <= alpha_max * (1.0 + 1e-5),
            "{name}: {worst_alpha} > {alpha_max}"
        );
        assert!(energy[0] > 0.0, "{name}: the storm moved the plant");
        assert!(
            energy[1] <= 4.0 * energy[0],
            "{name}: energy grew ({:.3e} -> {:.3e})",
            energy[0],
            energy[1]
        );
    }
}

#[test]
fn t0_reacts_to_gust_front() {
    // A gust front passing a plant: the T0 closed form's peak tip excursion is within 25 % of the
    // T1 integration's for the same plant and front.
    let model = cooked("broadleaf_tree", 16);
    let sp = SpeciesTable::new(&model, DT, 16);
    let mut field = WindField::with_mean([8.0, 0.0]);
    field.turbulence_override = Some(0.0);
    let front = GustFront {
        spawn_tick: 600,
        origin_m: [-150.0, 0.0],
        direction: [1.0, 0.0],
        speed_m_per_s: 9.0,
        strength_m_per_s: 8.0,
        lateral_extent_m: 300.0,
        rise_m: 15.0,
        decay_m: 60.0,
    };
    assert!(field.push_gust(front));
    let root = [0.0f32, 0.0, 0.0];
    let b = top_bone(&model);
    let tip = |q: &[f64]| -> f64 {
        (0..q.len().min(sp.modes))
            .map(|k| f64::from(sp.displacement_shapes[k * sp.bones + b][0]) * q[k])
            .sum()
    };
    // T1: settle in the mean wind, then let the front pass.
    let mut bank = ModalBank::new(vec![sp.clone()], vec![0]);
    let mut t1 = Vec::new();
    for tick in 0..(600 + 60 * 60) {
        bank.step(&[sample_input(&field, &sp, root, tick)], &[]);
        let q: Vec<f64> = bank.q(0, false).into_iter().map(f64::from).collect();
        t1.push(tip(&q));
    }
    let before = t1[599];
    let t1_peak = t1[600..].iter().fold(0.0f64, |a, v| a.max((v - before).abs()));
    // T0: the field's mean and profile at the sample points, the front as an event.
    let mut stats = T0Statistics {
        turbulence_intensity: 0.0,
        ..T0Statistics::default()
    };
    let frame = field.frame(0);
    for s in 0..sp.samples {
        let p = sp.sample_points[s];
        stats.sample_mean[s] = frame.sample(p).velocity;
        let z0 = field.roughness.z0_at(p[0], p[2]);
        stats.sample_profile[s] = mean_profile_factor(
            p[1] - field.ground_height_m,
            z0,
            field.canopy_height_m,
            field.canopy_attenuation,
        );
    }
    let modes = t0_modes(&sp, &stats);
    let event = [T0Event::Gust {
        spawn_tick: front.spawn_tick,
        origin_m: front.origin_m,
        direction: front.direction,
        speed_m_per_s: front.speed_m_per_s,
        strength_m_per_s: front.strength_m_per_s,
        lateral_extent_m: front.lateral_extent_m,
        rise_m: front.rise_m,
        decay_m: front.decay_m,
    }];
    let t0: Vec<f64> = (0..(600 + 60 * 60))
        .map(|tick| {
            tip(&t0_modal(
                &sp,
                &modes,
                &stats,
                root,
                &event,
                (tick + 1) as f64 / f64::from(HZ),
                HZ,
            ))
        })
        .collect();
    let t0_before = t0[599];
    let t0_peak = t0[600..].iter().fold(0.0f64, |a, v| a.max((v - t0_before).abs()));
    let ratio = t0_peak / t1_peak;
    println!(
        "gust front past a T0 and a T1 plant: peak tip excursion T1 {:.2} cm, T0 {:.2} cm (ratio {ratio:.3}); mean \
         deflection T1 {:.2} cm, T0 {:.2} cm",
        t1_peak * 100.0,
        t0_peak * 100.0,
        before * 100.0,
        t0_before * 100.0
    );
    assert!(t1_peak > 1e-3, "the front moved the T1 plant ({t1_peak} m)");
    assert!(
        (ratio - 1.0).abs() <= 0.25,
        "T0 peak {t0_peak} vs T1 peak {t1_peak}"
    );
}

/// A radial ground pulse of the world displacement field: horizontal displacement
/// `h exp(−ξ²/2w²)` along the outward radius, `ξ = r − c (t − t0)`; analytic acceleration.
struct RadialWave {
    center: [f32; 2],
    start_tick: f64,
    speed: f64,
    width: f64,
    height: f64,
}

impl WorldDisplacement for RadialWave {
    fn ground_motion(&self, x: f32, z: f32, tick: f64) -> GroundMotion {
        let dx = f64::from(x - self.center[0]);
        let dz = f64::from(z - self.center[1]);
        let r = (dx * dx + dz * dz).sqrt().max(1e-9);
        let t = (tick - self.start_tick) / f64::from(HZ);
        let xi = r - self.speed * t;
        let w2 = self.width * self.width;
        let p = (-xi * xi / (2.0 * w2)).exp();
        let c = self.speed;
        let acc = p * ((xi * c / w2).powi(2) - c * c / w2);
        let (ex, ez) = (dx / r, dz / r);
        GroundMotion {
            displacement: [(self.height * p * ex) as f32, 0.0, (self.height * p * ez) as f32],
            slope: [0.0, 0.0],
            acceleration: [
                (self.height * acc * ex) as f32,
                0.0,
                (self.height * acc * ez) as f32,
            ],
        }
    }
}

#[test]
fn ground_wave_base_excitation() {
    // A radial wave passes a T1 plant: the root follows the field, and the tip's motion relative
    // to the root matches a full-basis base-excitation reference with 8 modes plus the residual.
    let mut model = cooked("broadleaf_tree", 8);
    // No drag: the reference is the structure alone.
    model.params.drag_coefficient = 0.0;
    let sp = SpeciesTable::new(&model, DT, 8);
    let rig = build_rig(&test_tree(), &PlantMeshInput::default(), 256).expect("rig");
    let physical = PhysicalRig::new(&rig, preset("broadleaf_tree"), &[]).expect("physical");
    let full = ModalModel::analyze(&physical, physical.dofs()).expect("full basis");
    let wave = RadialWave {
        center: [-60.0, 5.0],
        start_tick: 0.0,
        speed: 30.0,
        width: 4.0,
        height: 0.03,
    };
    let root = [0.0f32, 0.0, 0.0];
    let b = top_bone(&model);
    let tip_rest = model.bones[b].tip;
    let mut bank = ModalBank::new(vec![sp.clone()], vec![0]);
    // The full basis, integrated with the same zero-order hold in f64.
    let nk = full.modes();
    let trans: Vec<_> = (0..nk)
        .map(|k| zoh_transition(full.omega[k], full.zeta[k], f64::from(DT)))
        .collect();
    let mut qf = vec![[0.0f64; 2]; nk];
    let (mut got, mut want, mut without) = (Vec::new(), Vec::new(), Vec::new());
    let mut worst_root = 0.0f64;
    let none: Vec<[f32; 3]> = Vec::new();
    for tick in 0..360u64 {
        let g = wave.ground_motion(root[0], root[2], tick as f64);
        bank.step(&[PlantInput::default().with_ground(&g)], &[]);
        let a = g.acceleration.map(f64::from);
        for k in 0..nk {
            let f = -(full.participation[k][0] * a[0]
                + full.participation[k][1] * a[1]
                + full.participation[k][2] * a[2]);
            let t = &trans[k];
            let s = qf[k];
            qf[k] = [
                f64::from(t.a[0]) * s[0] + f64::from(t.a[1]) * s[1] + f64::from(t.b[0]) * f,
                f64::from(t.a[2]) * s[0] + f64::from(t.a[3]) * s[1] + f64::from(t.b[1]) * f,
            ];
        }
        let q: Vec<f64> = qf.iter().map(|s| s[0]).collect();
        let theta = full.angles(&q, &[]);
        let ref_tip = physical.point_displacement(b, physical.bones[b].tip, &theta);
        want.push(ref_tip);
        // The run time: posed bones on the riding root; the tip relative to the root.
        let xf = bone_transforms(&sp, &bank.q(0, false), &bank.forces(0, false), &g.root_frame());
        let root_err = (0..3)
            .map(|c| (f64::from(xf[0].pivot[c]) - f64::from(sp.rest_pivot[0][c] + g.displacement[c])).abs())
            .fold(0.0f64, f64::max);
        worst_root = worst_root.max(root_err);
        let tip = transform_point(&xf[b], sp.rest_pivot[b], tip_rest);
        got.push([0, 1, 2].map(|c| f64::from(tip[c] - tip_rest[c] - g.displacement[c])));
        let xf0 = bone_transforms(&sp, &bank.q(0, false), &none, &RootFrame::IDENTITY);
        let tip0 = transform_point(&xf0[b], sp.rest_pivot[b], tip_rest);
        without.push([0, 1, 2].map(|c| f64::from(tip0[c] - tip_rest[c])));
    }
    let rms = |got: &[[f64; 3]]| {
        let d2: f64 = got
            .iter()
            .zip(&want)
            .map(|(a, b)| (0..3).map(|c| (a[c] - b[c]).powi(2)).sum::<f64>())
            .sum();
        let w2: f64 = want.iter().map(|b| b.iter().map(|x| x * x).sum::<f64>()).sum();
        (d2 / w2).sqrt()
    };
    let peak = want
        .iter()
        .map(|p| (p[0] * p[0] + p[1] * p[1] + p[2] * p[2]).sqrt())
        .fold(0.0f64, f64::max);
    let (e_with, e_without) = (rms(&got), rms(&without));
    println!(
        "ground wave: root error {worst_root:.2e} m; tip vs full basis ({nk} modes): 8 modes + residual {:.2} %, 8 modes \
         alone {:.2} % (peak {:.2} cm)",
        e_with * 100.0,
        e_without * 100.0,
        peak * 100.0
    );
    assert!(worst_root <= 1e-5, "the root follows the field ({worst_root} m)");
    assert!(peak > 1e-3, "the wave moves the tip ({peak} m)");
    assert!(e_with <= 0.02, "8 modes + residual: {:.2} %", e_with * 100.0);
}
