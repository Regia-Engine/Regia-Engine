// SPDX-License-Identifier: MPL-2.0
//! Spec 141 § 14 "Weather" bars on cooked plants (ADR-11116): rain weight against a re-cook with
//! the added mass, snow droop against the full static solve, snow shedding, and deterministic
//! storm breaks. The run time is `regia_render::foliage_dynamics::weather`.

use regia_asset_pipeline::plant_dynamics::{
    PhysicalRig, PlantMeshInput, PlantRig, RigBranch, RigBranches, build_rig, cook_rig,
};
use regia_render::foliage_dynamics::runtime::{ModalBank, PlantInput, SpeciesTable, displayed_angle};
use regia_render::foliage_dynamics::weather::{
    GRAVITY_M_S2, PlantBreaks, PlantSnow, PlantWeather, WeatherLoad, flaw_factor, plant_weather_params,
    weathered_table,
};
use regia_render::foliage_dynamics::{FoliagePreset, PlantBoneOverride, PlantDynamics, foliage_preset};
use regia_scene::wind_field::{GustFront, WindField};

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

/// The test tree with `leaf_m2` of leaves on every lateral bone (the trunk is bare).
fn leafy_rig(leaf_m2: f64) -> PlantRig {
    let mut rig = build_rig(&test_tree(), &PlantMeshInput::default(), 256).expect("rig");
    for bone in &mut rig.bones {
        if bone.branch > 0 {
            bone.leaf_area = leaf_m2;
            bone.leaf_drag_area = 0.5 * leaf_m2;
            let mid = [0, 1, 2].map(|c| 0.5 * (bone.pivot[c] + bone.tip[c]));
            bone.leaf_moment = mid.map(|c| c * 0.5 * leaf_m2);
            bone.leaf_envelope = 0.2;
        }
    }
    rig
}

fn sorted(mut v: Vec<f64>) -> Vec<f64> {
    v.sort_by(f64::total_cmp);
    v
}

/// Spec 141 § 14 Weather: the rain's added mass lowers each mode by the first-order perturbation
/// within 2 % of a re-cook with the added mass.
#[test]
fn rain_lowers_frequencies() {
    let rig = leafy_rig(0.6);
    for name in ["broadleaf_tree", "shrub", "conifer"] {
        let p = preset(name);
        let dry = cook_rig(&rig, p, &[], 8).expect("dry cook");
        let load = WeatherLoad::new(
            &dry,
            PlantWeather {
                wetness: 1.0,
                snow_depth_m: 0.0,
            },
            8,
        );
        let water: f64 = load.rain_kg.iter().sum();
        assert!(water > 0.1, "{name}: the leaves hold water ({water} kg)");
        let overrides: Vec<PlantBoneOverride> = dry
            .bones
            .iter()
            .zip(&load.rain_kg)
            .enumerate()
            .filter(|(_, (_, dm))| **dm > 0.0)
            .map(|(b, (bone, dm))| PlantBoneOverride {
                bones: vec![b as u16],
                stiffness_scale: 1.0,
                mass_scale: ((f64::from(bone.mass_kg) + dm) / f64::from(bone.mass_kg)) as f32,
                damping_scale: 1.0,
                drag_scale: 1.0,
            })
            .collect();
        let wet = cook_rig(&rig, p, &overrides, 8).expect("wet re-cook");
        let perturbed = sorted(load.frequencies(&dry));
        let recooked = sorted(wet.modes.iter().map(|m| f64::from(m.omega)).collect());
        let base = sorted(dry.modes.iter().map(|m| f64::from(m.omega)).collect());
        let mut worst = 0.0f64;
        for k in 0..perturbed.len() {
            let err = (perturbed[k] - recooked[k]).abs() / recooked[k];
            worst = worst.max(err);
            println!(
                "{name} mode {k}: dry {:.3} Hz, perturbed {:.3} Hz, re-cook {:.3} Hz (drop {:.2} %, error {:.3} %)",
                base[k] / std::f64::consts::TAU,
                perturbed[k] / std::f64::consts::TAU,
                recooked[k] / std::f64::consts::TAU,
                100.0 * (1.0 - recooked[k] / base[k]),
                100.0 * err
            );
            assert!(err <= 0.02, "{name} mode {k}: {perturbed:?} vs {recooked:?}");
            assert!(perturbed[k] <= base[k] + 1e-9, "rain never raises a frequency");
        }
        let drop = 1.0 - recooked[0] / base[0];
        assert!(drop > 0.01, "{name}: the water matters ({:.2} %)", 100.0 * drop);
        println!("{name}: worst error {:.3} %", 100.0 * worst);
    }
    // Dry weather changes nothing.
    let dry = cook_rig(&rig, preset("broadleaf_tree"), &[], 8).expect("dry");
    let none = WeatherLoad::new(&dry, PlantWeather::DRY, 8);
    assert!(none.frequency_scale.iter().all(|s| *s == 1.0));
    assert!(none.static_load(&dry, &[]).is_zero());
}

/// The displayed joint angles (unclamped, `2B` values in the cook's dof order) of plant 0.
fn runtime_angles(sp: &SpeciesTable, bank: &ModalBank) -> Vec<f64> {
    let q = bank.q(0, false);
    let forces = bank.forces(0, false);
    let mut out = vec![0.0f64; 2 * sp.bones];
    for b in 0..sp.bones {
        for (a, slot) in out[2 * b..2 * b + 2].iter_mut().enumerate() {
            let mut v = 0.0f64;
            for (k, qk) in q.iter().enumerate() {
                v += f64::from(sp.angle_shapes[k * sp.bones + b][a]) * f64::from(*qk);
            }
            for (s, f) in forces.iter().enumerate().take(sp.samples) {
                let r = sp.residual[b * sp.samples + s][a];
                v += f64::from(r[0] * f[0] + r[1] * f[1] + r[2] * f[2]);
            }
            *slot = v;
        }
    }
    out
}

/// Every bone tip's linear displacement for joint angles `theta`.
fn tip_displacements(physical: &PhysicalRig, theta: &[f64]) -> Vec<[f64; 3]> {
    (0..physical.bones.len())
        .map(|b| physical.point_displacement(b, physical.bones[b].tip, theta))
        .collect()
}

/// Spec 141 § 14 Weather: the snow droop the run time settles on (8 modes plus the static
/// residual, integrated by the modal bank) is within 2 % of the full static solve of the same
/// snow load.
#[test]
fn snow_droop_matches_static_solve() {
    let rig = leafy_rig(1.0);
    for name in ["conifer", "broadleaf_tree"] {
        let p = preset(name);
        let dry = cook_rig(&rig, p, &[], 8).expect("cook");
        let physical = PhysicalRig::new(&rig, p, &[]).expect("physical rig");
        let weather = PlantWeather {
            wetness: 0.0,
            snow_depth_m: 0.3,
        };
        let load = WeatherLoad::new(&dry, weather, 8);
        let snow: f64 = load.snow_kg.iter().sum();
        assert!(snow > 0.5, "{name}: snow settles ({snow} kg)");
        // The full static solve: θ = K⁻¹ Σ_b J_bᵀ F_b with each bone's weight at its midpoint.
        let mut g = vec![0.0f64; physical.dofs()];
        for (b, bone) in physical.bones.iter().enumerate() {
            let f = [0.0, -GRAVITY_M_S2 * load.snow_kg[b], 0.0];
            for (d, col) in physical.point_jacobian_sparse(b, bone.midpoint()) {
                g[d] += col[0] * f[0] + col[1] * f[1] + col[2] * f[2];
            }
        }
        let full = tip_displacements(&physical, &physical.static_solve(&g));
        // The run time: the weathered table, the static load, integrated to rest.
        let base = SpeciesTable::new(&dry, DT, 8);
        let sp = weathered_table(&base, &load);
        let mut bank = ModalBank::new(vec![sp.clone()], vec![0]);
        bank.set_static_load(0, load.static_load(&dry, &[]).renormalized(&load.frequency_scale));
        for _ in 0..3600 {
            bank.step(&[PlantInput::default()], &[]);
        }
        let ours = tip_displacements(&physical, &runtime_angles(&sp, &bank));
        // Without the residual: the modes alone.
        let modal_only: Vec<f64> = {
            let q = bank.q(0, false);
            let mut out = vec![0.0f64; 2 * sp.bones];
            for b in 0..sp.bones {
                for a in 0..2 {
                    out[2 * b + a] = q
                        .iter()
                        .enumerate()
                        .map(|(k, qk)| f64::from(sp.angle_shapes[k * sp.bones + b][a]) * f64::from(*qk))
                        .sum();
                }
            }
            out
        };
        let modes = tip_displacements(&physical, &modal_only);
        let peak = full
            .iter()
            .map(|d| (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt())
            .fold(0.0f64, f64::max);
        let rms = |x: &[[f64; 3]]| {
            let s: f64 = x
                .iter()
                .zip(&full)
                .map(|(a, b)| (0..3).map(|c| (a[c] - b[c]).powi(2)).sum::<f64>())
                .sum();
            (s / x.len() as f64).sqrt() / peak
        };
        let (err, err_modes) = (rms(&ours), rms(&modes));
        println!(
            "{name}: {snow:.2} kg of snow, peak tip droop {:.1} mm; RMS tip error {:.3} % (modes alone {:.2} %)",
            1000.0 * peak,
            100.0 * err,
            100.0 * err_modes
        );
        assert!(peak > 1e-3, "{name}: the snow droops the plant ({peak} m)");
        assert!(err <= 0.02, "{name}: {err}");
        // The droop is downward at the laterals' tips.
        let top_lateral = (0..physical.bones.len())
            .filter(|b| rig.bones[*b].branch > 0)
            .max_by(|a, b| physical.bones[*a].tip[1].total_cmp(&physical.bones[*b].tip[1]))
            .expect("a lateral");
        assert!(ours[top_lateral][1] < 0.0);
    }
}

/// Spec 141 § 14 Weather: as the snow deepens, a bone passing the shed threshold sheds its
/// subtree's snow; the load resets and the plant springs up through its modes (past its rest
/// pose, then ringing down).
#[test]
fn snow_sheds_past_threshold() {
    // A heavily leafed tree: the full hold loads the lateral joints past half their rupture stress.
    let rig = leafy_rig(3.0);
    let p = preset("conifer");
    let dry = cook_rig(&rig, p, &[], 8).expect("cook");
    let params = plant_weather_params("conifer");
    let base = SpeciesTable::new(&dry, DT, 8);
    let full = WeatherLoad::new(
        &dry,
        PlantWeather {
            wetness: 0.0,
            snow_depth_m: params.snow_hold_m as f32,
        },
        8,
    );
    let sp = weathered_table(&base, &full);
    let mut bank = ModalBank::new(vec![sp.clone()], vec![0]);
    let mut snow = PlantSnow::full(&dry);
    // The top lateral's tip, the bone whose height the test follows.
    let tip_bone = (0..dry.bones.len())
        .filter(|b| rig.bones[*b].branch > 0)
        .max_by(|a, b| dry.bones[*a].tip[1].total_cmp(&dry.bones[*b].tip[1]))
        .expect("a lateral");
    let tip_y = |bank: &ModalBank| {
        let xf = regia_render::foliage_dynamics::runtime::bone_transforms(
            &sp,
            &bank.q(0, false),
            &bank.forces(0, false),
            &regia_render::foliage_dynamics::runtime::RootFrame::IDENTITY,
        );
        regia_render::foliage_dynamics::runtime::transform_point(
            &xf[tip_bone],
            dry.bones[tip_bone].pivot,
            dry.bones[tip_bone].tip,
        )[1]
    };
    let rest_y = dry.bones[tip_bone].tip[1];
    // The snow deepens over 10 s (the load follows the depth), until a shed.
    let ramp = 600u64;
    let mut shed_tick = None;
    let mut worst_before = 0.0f32;
    for tick in 0..ramp * 2 {
        let depth = params.snow_hold_m as f32 * (tick as f32 / ramp as f32).min(1.0);
        let now = WeatherLoad::new(
            &dry,
            PlantWeather {
                wetness: 0.0,
                snow_depth_m: depth,
            },
            8,
        );
        let scaled = now
            .static_load(&dry, &snow.fraction)
            .renormalized(&full.frequency_scale);
        bank.set_static_load(0, scaled);
        bank.step(&[PlantInput::default()], &[]);
        let q = bank.q(0, false);
        let forces = bank.forces(0, false);
        let sheds = snow.shed(&dry, &sp, &now, &q, &forces);
        if !sheds.is_empty() {
            shed_tick = Some(tick);
            println!("tick {tick}: depth {depth:.3} m, sheds {sheds:?}");
            assert!(sheds.iter().all(|s| s.mass_kg > 0.0));
            break;
        }
        for b in 0..dry.bones.len() {
            worst_before = worst_before.max(displayed_angle(&sp, b, &q, &forces));
        }
    }
    let shed_tick = shed_tick.expect("the deepening snow sheds");
    assert!(shed_tick > 0, "not on the first tick: the load had to build");
    assert!(snow.sheds > 0);
    let shed_bones: Vec<usize> = (0..dry.bones.len())
        .filter(|b| snow.fraction[*b] == 0.0)
        .collect();
    assert!(!shed_bones.is_empty());
    let droop_y = tip_y(&bank);
    println!("worst bend before the shed {worst_before:.3} rad; tip at {droop_y:.4} m, rest {rest_y:.4} m");
    assert!(droop_y < rest_y, "the snow drooped the tip");
    // The load resets: the shed bones carry nothing; the plant rises through its modes.
    let after = WeatherLoad::new(
        &dry,
        PlantWeather {
            wetness: 0.0,
            snow_depth_m: params.snow_hold_m as f32,
        },
        8,
    );
    let remaining = after.static_load(&dry, &snow.fraction);
    let mut top = f32::NEG_INFINITY;
    let mut late = 0.0f32;
    let settle = after_rest(
        &mut bank,
        remaining.renormalized(&full.frequency_scale),
        1200,
        tip_y,
    );
    for (t, y) in settle.iter().enumerate() {
        top = top.max(*y);
        if t >= 900 {
            late = late.max((*y - settle[settle.len() - 1]).abs());
        }
    }
    let equilibrium = settle[settle.len() - 1];
    println!("after the shed: highest {top:.4} m, settles at {equilibrium:.4} m (rest {rest_y:.4} m)");
    assert!(top > droop_y + 0.5 * (equilibrium - droop_y), "it springs up");
    assert!(
        top > equilibrium + 1e-4,
        "it overshoots its new equilibrium (rings through its modes)"
    );
    assert!(late < 0.25 * (top - equilibrium), "and rings down");
}

/// Runs `ticks` calm ticks with `load` and returns `follow` of the bank after each.
fn after_rest(
    bank: &mut ModalBank,
    load: regia_render::foliage_dynamics::weather::StaticLoad,
    ticks: usize,
    follow: impl Fn(&ModalBank) -> f32,
) -> Vec<f32> {
    bank.set_static_load(0, load);
    (0..ticks)
        .map(|_| {
            bank.step(&[PlantInput::default()], &[]);
            follow(bank)
        })
        .collect()
}

fn sample_input(field: &WindField, sp: &SpeciesTable, tick: u64) -> PlantInput {
    let frame = field.frame(tick);
    let mut input = PlantInput::default();
    for s in 0..sp.samples {
        let p = sp.sample_points[s];
        let w = frame.sample([p[0], p[1] + 0.01, p[2]]);
        let v = w.velocity;
        let speed = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
        let intensity = if speed > 0.1 { w.turbulence / speed } else { 0.0 };
        input.wind[s] = [v[0], v[1], v[2], intensity];
    }
    input
}

/// A storm on one plant for `ticks` ticks: the breaks in order.
fn storm(model: &PlantDynamics, drag_scale: f32, ticks: u64) -> Vec<(u64, u16, f32)> {
    let mut sp = SpeciesTable::new(model, DT, 8);
    for d in &mut sp.sample_drag {
        *d *= drag_scale;
    }
    let mut bank = ModalBank::new(vec![sp.clone()], vec![0]);
    let mut field = WindField::with_mean([0.0, 0.0]);
    field.gustiness = 0.7;
    field.seed = 0x5707_0001;
    field.tick_hz = HZ;
    let mut breaks = PlantBreaks::new(model, flaw_factor(0xabad_cafe, 42));
    for tick in 0..ticks {
        // The storm builds over 10 s to 32 m/s.
        let ramp = (tick as f32 / 600.0).min(1.0);
        field.mean_m_per_s = [32.0 * ramp, 6.0 * ramp];
        if tick % 600 == 0 && tick > 0 {
            field.gusts.retain(|g| tick.saturating_sub(g.spawn_tick) < 1_200);
            field.push_gust(GustFront {
                spawn_tick: tick,
                origin_m: [-200.0, 0.0],
                direction: [1.0, 0.0],
                speed_m_per_s: 36.0,
                strength_m_per_s: 30.0,
                lateral_extent_m: 300.0,
                rise_m: 15.0,
                decay_m: 60.0,
            });
        }
        bank.step(&[sample_input(&field, &sp, tick)], &[]);
        if breaks
            .check(model, &sp, &bank.q(0, false), &bank.forces(0, false), tick)
            .is_some()
        {
            // The broken subtree no longer catches the wind.
            bank.set_species_table(0, breaks.broken_table(model, &sp));
        }
    }
    breaks
        .breaks
        .iter()
        .map(|b| {
            let mass: f32 = b.bones.iter().map(|i| model.bones[usize::from(*i)].mass_kg).sum();
            assert!(
                (b.mass_kg - mass).abs() <= 1e-4 * mass.max(1.0),
                "the debris carries the cooked mass"
            );
            assert!(b.bones[0] == b.bone && b.hull.len() >= 12);
            (b.tick, b.bone, b.mass_kg)
        })
        .collect()
}

/// Spec 141 § 14 Weather: a storm breaks the same bone at the same tick on two runs; the debris
/// carries the subtree's cooked mass; a non-breakable preset never breaks. (The debris body in
/// the physics world is `regia_framework/tests/foliage_breaks.rs`.)
#[test]
fn storm_breaks_are_deterministic() {
    let rig = leafy_rig(0.6);
    let tree = cook_rig(&rig, preset("broadleaf_tree"), &[], 8).expect("tree");
    assert!(tree.params.breakable);
    let a = storm(&tree, 40.0, 3_600);
    let b = storm(&tree, 40.0, 3_600);
    println!("breaks: {a:?}");
    assert!(!a.is_empty(), "the storm breaks something");
    assert_eq!(a, b, "the same bone at the same tick");
    assert!(a[0].0 > 0, "the storm has to build before a joint fails");
    assert!(
        a.len() < tree.bones.len() / 2,
        "a broken subtree stops loading the rest: no cascade to the root ({} breaks)",
        a.len()
    );
    let flaw = flaw_factor(0xabad_cafe, 42);
    assert!((0.6..=1.0).contains(&flaw));
    assert_eq!(flaw, flaw_factor(0xabad_cafe, 42));
    assert_ne!(flaw, flaw_factor(0xabad_cafe, 43));
    let shrub = cook_rig(&rig, preset("shrub"), &[], 8).expect("shrub");
    assert!(!shrub.params.breakable);
    assert!(
        storm(&shrub, 40.0, 3_600).is_empty(),
        "a non-breakable preset never breaks"
    );
}
