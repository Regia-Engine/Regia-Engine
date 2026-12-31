// SPDX-License-Identifier: MPL-2.0
//! Integration tests for external foliage force sources, permanent lean/flattening, radial
//! blowdown, and deterministic tree fracture (ADR-15928).

use std::sync::Arc;

use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_render::Camera;
use regia_render::JointMatrix;
use regia_render::foliage_dynamics::blowdown::{
    BlowdownForest, BlowdownForestSnapshot, BlowdownSpecies, FoliageBlowdownOverride, FoliageBlowdownState,
    FoliageForceKind, FoliageForceSource, FoliageForceSources,
};
use regia_render::foliage_dynamics::perpendicular_axes;
use regia_render::foliage_dynamics::system::{
    FoliageClock, FoliageDynamicsPlugin, FoliageDynamicsRuntime, FoliagePlantModel,
};
use regia_render::foliage_dynamics::{
    ClusterGroupBounds, FoliageDynamics, MAX_WIND_SAMPLES, NO_PARENT, PlantBone, PlantCylinder,
    PlantDynamics, PlantMode, PlantRuntimeParams,
};
use regia_render::runtime::SkinJoints;
use regia_scene::Transform;
use regia_scene::propagate::propagate_transforms;

/// Builds a deterministic branched conifer tree model (vertical trunk + four lateral limbs)
/// suitable for testing downwash limb bending, plastic lean, and stem/branch fracture.
fn branched_conifer_model() -> PlantDynamics {
    // Bone 0: lower trunk (0 -> 3 m)
    // Bone 1: upper trunk (3 -> 6 m)
    // Bones 2..6: four lateral branches at height 3.5 m extending in +X, -X, +Z, -Z (2.5 m long)
    let dirs = [
        ([0.0, 0.0, 0.0], [0.0, 3.0, 0.0], NO_PARENT, 0u8, 0.16f32, 0u8),
        ([0.0, 3.0, 0.0], [0.0, 6.0, 0.0], 0u16, 1u8, 0.11f32, 1u8),
        ([0.0, 3.5, 0.0], [2.5, 4.0, 0.0], 1u16, 2u8, 0.045f32, 2u8),
        ([0.0, 3.5, 0.0], [-2.5, 4.0, 0.0], 1u16, 2u8, 0.045f32, 2u8),
        ([0.0, 3.5, 0.0], [0.0, 4.0, 2.5], 1u16, 2u8, 0.045f32, 3u8),
        ([0.0, 3.5, 0.0], [0.0, 4.0, -2.5], 1u16, 2u8, 0.045f32, 3u8),
    ];
    let nb = dirs.len();
    let ns = 4usize.min(MAX_WIND_SAMPLES);
    let mut bones = Vec::with_capacity(nb);
    for (b, &(pivot, tip, parent, depth, radius_m, sample)) in dirs.iter().enumerate() {
        let d = [
            f64::from(tip[0] - pivot[0]),
            f64::from(tip[1] - pivot[1]),
            f64::from(tip[2] - pivot[2]),
        ];
        let (a0, _) = perpendicular_axes(d);
        let len = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt() as f32;
        let inertia = std::f32::consts::FRAC_PI_4 * radius_m.powi(4);
        let section_modulus = std::f32::consts::FRAC_PI_4 * radius_m.powi(3);
        let stiffness = (7.5e9 * inertia / len.max(0.5)).max(80.0);
        let cop = [
            0.5 * (pivot[0] + tip[0]),
            0.5 * (pivot[1] + tip[1]),
            0.5 * (pivot[2] + tip[2]),
        ];
        bones.push(PlantBone {
            parent,
            pivot,
            tip,
            axis0: a0.map(|v| v as f32),
            radius_m,
            capsule_radius_m: radius_m + 0.25,
            mass_kg: if b < 2 { 110.0 - 30.0 * b as f32 } else { 14.0 },
            stiffness,
            drag_area_m2: if b < 2 { 1.4 } else { 2.4 },
            center_of_pressure: cop,
            section_modulus_m3: section_modulus,
            sample,
            depth,
        });
    }
    let sample_points = vec![[0.0, 1.5, 0.0], [0.0, 4.5, 0.0], [1.5, 3.8, 0.0], [0.0, 3.8, 1.5]];
    // Four mass-normalized modes (Φ^T M Φ = I): two trunk sway modes (X/Z) and two lateral branch
    // droop/flap modes.
    let nk = 4usize;
    let modes = vec![
        PlantMode {
            omega: std::f32::consts::TAU * 0.65,
            zeta: 0.10,
            participation: [0.8, 0.0, 0.0],
        },
        PlantMode {
            omega: std::f32::consts::TAU * 0.68,
            zeta: 0.10,
            participation: [0.0, 0.0, 0.8],
        },
        PlantMode {
            omega: std::f32::consts::TAU * 0.95,
            zeta: 0.12,
            participation: [0.0, 0.9, 0.0],
        },
        PlantMode {
            omega: std::f32::consts::TAU * 1.25,
            zeta: 0.12,
            participation: [0.3, 0.7, 0.3],
        },
    ];
    let mut angle_shapes = vec![[0.0f32; 2]; nk * nb];
    let mut displacement_shapes = vec![[0.0f32; 3]; nk * nb];
    // Mode 0: X sway of trunk + limbs.
    for b in 0..nb {
        angle_shapes[b] = [0.09, 0.0];
        let h = bones[b].tip[1].max(0.5);
        displacement_shapes[b] = [0.09 * h, 0.0, 0.0];
    }
    // Mode 1: Z sway of trunk + limbs.
    for b in 0..nb {
        angle_shapes[nb + b] = [0.0, 0.09];
        let h = bones[b].tip[1].max(0.5);
        displacement_shapes[nb + b] = [0.0, 0.0, 0.09 * h];
    }
    // Mode 2: symmetric downward limb droop under vertical downwash (align each branch's rotation
    // axes so (u × (cop − pivot)).y < 0 on all four opposing limbs).
    for (b, bone) in bones.iter().enumerate().skip(2) {
        let r = [
            bone.center_of_pressure[0] - bone.pivot[0],
            bone.center_of_pressure[1] - bone.pivot[1],
            bone.center_of_pressure[2] - bone.pivot[2],
        ];
        let ax0 = bone.axis0;
        let ax1 = bone.axis1().map(|v| v as f32);
        let dy0 = ax0[2] * r[0] - ax0[0] * r[2];
        let dy1 = ax1[2] * r[0] - ax1[0] * r[2];
        let norm = dy0.hypot(dy1).max(1.0e-5);
        let theta = 0.28f32;
        angle_shapes[2 * nb + b] = [-dy0 / norm * theta, -dy1 / norm * theta];
        displacement_shapes[2 * nb + b] = [0.0, -(theta * norm), 0.0];
    }
    // Mode 3: asymmetric limb flap.
    for b in 2..nb {
        let sign = if b.is_multiple_of(2) { 1.0 } else { -1.0 };
        angle_shapes[3 * nb + b] = [0.20 * sign, -0.14];
        displacement_shapes[3 * nb + b] = [0.12 * sign, -0.25, 0.12];
    }
    // Normalize each mode eigenvector to unit generalized mass (Φ^T M Φ = 1) as required by ModalBank.
    for k in 0..nk {
        let mut m_eff = 0.0f32;
        for b in 0..nb {
            let d = displacement_shapes[k * nb + b];
            let d2 = d[0] * d[0] + d[1] * d[1] + d[2] * d[2];
            m_eff += bones[b].mass_kg * d2;
        }
        let inv = 1.0 / m_eff.max(1.0e-6).sqrt();
        for b in 0..nb {
            angle_shapes[k * nb + b][0] *= inv;
            angle_shapes[k * nb + b][1] *= inv;
            displacement_shapes[k * nb + b][0] *= inv;
            displacement_shapes[k * nb + b][1] *= inv;
            displacement_shapes[k * nb + b][2] *= inv;
        }
    }
    let mut wind_projections = vec![[0.0f32; 3]; nk * ns];
    for k in 0..nk {
        for s in 0..ns {
            let mut sum = [0.0f32; 3];
            for b in 0..nb {
                if usize::from(bones[b].sample) == s {
                    let d = displacement_shapes[k * nb + b];
                    sum = [sum[0] + d[0], sum[1] + d[1], sum[2] + d[2]];
                }
            }
            wind_projections[k * ns + s] = sum;
        }
    }
    // Static residual gives immediate local joint response to sample forces.
    let mut residual = vec![[[0.0f32; 3]; 2]; nb * ns];
    for b in 0..nb {
        let s = usize::from(bones[b].sample);
        let inv_k = 1.0 / bones[b].stiffness.max(100.0);
        residual[b * ns + s] = [[inv_k * 1.4, -inv_k * 1.2, 0.0], [0.0, -inv_k * 0.8, inv_k * 1.4]];
    }
    PlantDynamics {
        preset: "conifer".into(),
        params: PlantRuntimeParams {
            drag_coefficient: 0.75,
            reconfiguration_exponent: -0.45,
            leaf_width_m: 0.02,
            alpha_max_rad: 1.25,
            modulus_of_rupture_pa: 5.5e7,
            breakable: true,
        },
        bones,
        total_mass_kg: 246.0,
        cylinder: PlantCylinder {
            base: [0.0; 3],
            radius: 2.8,
            height: 6.0,
        },
        sample_points,
        modes,
        angle_shapes,
        displacement_shapes,
        wind_projections,
        residual,
        binding: Vec::new(),
        cluster_groups: ClusterGroupBounds::default(),
    }
}

fn setup_app() -> App {
    let mut app = App::new();
    app.add_systems(PostUpdate, propagate_transforms);
    app.add_plugins(FoliageDynamicsPlugin);
    {
        let mut clock = app.world_mut().resource_mut::<FoliageClock>();
        clock.hz = 60.0;
        clock.auto_advance = true;
    }
    app.world_mut().spawn((
        Transform::from_translation(Vec3::new(0.0, 2.0, 12.0)),
        Camera::default(),
    ));
    app
}

fn palette_delta(a: &[JointMatrix], b: &[JointMatrix]) -> f32 {
    a.iter()
        .zip(b)
        .flat_map(|(x, y)| x.m.iter().flatten().zip(y.m.iter().flatten()))
        .map(|(u, v)| (u - v).abs())
        .fold(0.0f32, f32::max)
}

#[test]
fn downwash_source_bends_nearby_limbs_and_follows_moving_source() {
    let mut app = setup_app();
    let model = Arc::new(branched_conifer_model());
    let plant_a = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 0.0, 0.0)),
            FoliageDynamics::default(),
            FoliagePlantModel(Arc::clone(&model)),
        ))
        .id();
    let plant_b = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(40.0, 0.0, 0.0)),
            FoliageDynamics::default(),
            FoliagePlantModel(Arc::clone(&model)),
        ))
        .id();

    // Prime rest pose with calm air and no external sources.
    for _ in 0..3 {
        app.update();
    }
    let rest_a = app
        .world()
        .get::<SkinJoints>(plant_a)
        .expect("skin a")
        .palette
        .clone();
    let rest_b = app
        .world()
        .get::<SkinJoints>(plant_b)
        .expect("skin b")
        .palette
        .clone();

    // Spawn a moving rotorcraft entity carrying a FoliageForceSource downwash cone over plant A.
    let rotor = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(1.5, 11.0, 0.0)),
            FoliageForceSource {
                kind: FoliageForceKind::downwash_from_thrust(8_000.0),
                ..FoliageForceSource::default()
            },
        ))
        .id();

    for _ in 0..45 {
        app.update();
    }
    let under_a_pose = app
        .world()
        .get::<SkinJoints>(plant_a)
        .expect("skin a")
        .palette
        .clone();
    let under_b_pose = app
        .world()
        .get::<SkinJoints>(plant_b)
        .expect("skin b")
        .palette
        .clone();
    let rt = app.world().resource::<FoliageDynamicsRuntime>();
    let bend_a_phase1 = rt.plant_blowdown(plant_a).expect("bd a").current_bend_rad;
    let bend_b_phase1 = rt.plant_blowdown(plant_b).expect("bd b").current_bend_rad;
    let delta_a_phase1 = palette_delta(&under_a_pose, &rest_a);
    let delta_b_phase1 = palette_delta(&under_b_pose, &rest_b);
    assert!(
        bend_a_phase1 > 0.05 && delta_a_phase1 > 0.05,
        "downwash must bend limbs of plant A: bend={bend_a_phase1}, delta={delta_a_phase1}"
    );
    assert!(
        bend_b_phase1 < 1.0e-4 && delta_b_phase1 < 1.0e-4,
        "distant plant B must stay still while source is at A: bend={bend_b_phase1}, delta={delta_b_phase1}"
    );

    // Move the rotorcraft over plant B (x = 41.5 m) and verify bend follows the moving source.
    app.world_mut()
        .get_mut::<Transform>(rotor)
        .expect("rotor")
        .translation = Vec3::new(41.5, 11.0, 0.0);

    for _ in 0..120 {
        app.update();
    }
    let rt = app.world().resource::<FoliageDynamicsRuntime>();
    let bend_a_phase2 = rt.plant_blowdown(plant_a).expect("bd a").current_bend_rad;
    let bend_b_phase2 = rt.plant_blowdown(plant_b).expect("bd b").current_bend_rad;
    let moved_b_pose = app
        .world()
        .get::<SkinJoints>(plant_b)
        .expect("skin b")
        .palette
        .clone();
    assert!(
        bend_b_phase2 > 0.05 && palette_delta(&moved_b_pose, &rest_b) > 0.05,
        "plant B must bend once downwash source moves over it: bend={bend_b_phase2}"
    );
    assert!(
        bend_a_phase2 < bend_a_phase1 * 0.5,
        "plant A must relax once the downwash source moves away: phase1={bend_a_phase1}, phase2={bend_a_phase2}"
    );
}

#[test]
fn permanent_lean_and_fracture_persist_across_scene_reload() {
    let mut app = setup_app();
    let model = Arc::new(branched_conifer_model());
    let tree = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(120.0, 0.0, 0.0)),
            FoliageDynamics::default(),
            FoliagePlantModel(Arc::clone(&model)),
            FoliageBlowdownOverride {
                yield_scale: 0.65,
                stem_strength_scale: 0.55,
                root_strength_scale: 0.75,
            },
        ))
        .id();

    for _ in 0..2 {
        app.update();
    }
    let rest_palette = app.world().get::<SkinJoints>(tree).expect("skin").palette.clone();

    // Detonate a radial shock front at the origin pointing along +X toward the tree at x = 120 m.
    app.world_mut().resource_mut::<FoliageForceSources>().add(
        [0.0, 0.0, 0.0],
        FoliageForceKind::shock_front(343.0, 500_000.0, 0.8, 2),
        None,
    );

    for _ in 0..160 {
        app.update();
    }

    let saved_state = app
        .world()
        .get::<FoliageBlowdownState>(tree)
        .expect("damaged plant must receive FoliageBlowdownState component")
        .clone();
    assert!(
        saved_state.is_damaged(),
        "expected permanent lean/fracture: {saved_state:?}"
    );
    assert!(
        saved_state.lean_angle_rad() > 0.25 || !saved_state.fractured_bones.is_empty(),
        "expected permanent lean or fractured bones: {saved_state:?}"
    );
    if saved_state.lean_angle_rad() > 0.1 {
        let dir = saved_state.lean_direction_xz();
        assert!(
            dir[0] > 0.9,
            "tree at +X must lean away from origin along +X: {dir:?}"
        );
    }

    // Round-trip through RON (as demo/scene persistence does) into a fresh calm App.
    let ron = ron::ser::to_string_pretty(&saved_state, regia_core::ron_pretty()).expect("ron");
    let reloaded: FoliageBlowdownState = ron::from_str(&ron).expect("parse");
    assert_eq!(reloaded, saved_state);

    let mut fresh = setup_app();
    let restored_tree = fresh
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(120.0, 0.0, 0.0)),
            FoliageDynamics::default(),
            FoliagePlantModel(Arc::clone(&model)),
            reloaded.clone(),
        ))
        .id();
    for _ in 0..4 {
        fresh.update();
    }
    let restored_palette = fresh
        .world()
        .get::<SkinJoints>(restored_tree)
        .expect("restored skin")
        .palette
        .clone();
    assert!(
        palette_delta(&restored_palette, &rest_palette) > 0.1,
        "reloaded aftermath plant must preserve its permanent deformed/broken pose in calm air"
    );
    let rt_fresh = fresh.world().resource::<FoliageDynamicsRuntime>();
    assert_eq!(
        rt_fresh.hidden_bones(restored_tree),
        saved_state.fractured_bones,
        "broken bones stay hidden after reload"
    );
}

#[test]
fn shock_front_at_1500m_flattens_grass_snaps_and_fells_radially_deterministically() {
    let build_and_run = || {
        let mut forest = BlowdownForest::new(0x1500_feed);
        let conifer = forest.add_species(BlowdownSpecies::from_preset("conifer", 18.0, 0.24));
        let broadleaf = forest.add_species(BlowdownSpecies::from_preset("broadleaf_tree", 15.0, 0.22));
        let grass = forest.add_species(BlowdownSpecies::from_preset("grass_clump", 0.55, 0.008));

        // 720 instances distributed across all 360 degrees at radii from 200 m out to 1500 m.
        for ring in 0..12 {
            let r = 200.0 + ring as f32 * (1300.0 / 11.0);
            for sector in 0..60 {
                let theta = (sector as f32 / 60.0) * std::f32::consts::TAU;
                let pos = [r * theta.cos(), 0.0, r * theta.sin()];
                let sp = match sector % 3 {
                    0 => conifer,
                    1 => broadleaf,
                    _ => grass,
                };
                forest.add_instance(sp, pos, 1.0);
            }
        }

        let mut sources = FoliageForceSources::default();
        sources
            .add(
                [0.0, 0.0, 0.0],
                FoliageForceKind::shock_front(343.0, 420_000.0, 0.85, 0),
                None,
            )
            .expect("shock");

        let mut total_fractures = Vec::new();
        for tick in 0..340 {
            let _ = forest.step(tick, 60.0, [0.0, 0.0], &sources);
            total_fractures.extend(forest.take_fractures());
        }
        (forest, total_fractures)
    };

    let (forest_a, fractures_a) = build_and_run();
    let (forest_b, fractures_b) = build_and_run();
    assert_eq!(
        forest_a.state_digest(),
        forest_b.state_digest(),
        "fixed-step blowdown must be bit-deterministic"
    );
    assert_eq!(
        fractures_a, fractures_b,
        "fracture event stream must be bit-deterministic"
    );

    let summary = forest_a.summary();
    assert!(
        summary.flattened >= 200,
        "grass and plants flattened: {summary:?}"
    );
    assert!(
        summary.felled >= 50,
        "trees felled across radial field: {summary:?}"
    );
    assert!(
        summary.limb_fractured + summary.trunk_fractured >= 20,
        "trees snapped by shock front: {summary:?}"
    );
    assert!(!fractures_a.is_empty());

    // Check radial alignment of felled trees and outer 1.5 km ring grass flattening.
    let mut felled_checked = 0usize;
    let mut min_dot = 1.0f32;
    let mut outer_grass_flat = 0usize;
    for i in 0..forest_a.len() {
        let inst = forest_a.instance_state(i).expect("inst");
        let dist = inst.position[0].hypot(inst.position[2]);
        let rhat = [inst.position[0] / dist, inst.position[2] / dist];
        if inst.felled {
            let dir = inst.lean_direction_xz();
            let d = dir[0] * rhat[0] + dir[1] * rhat[1];
            min_dot = min_dot.min(d);
            felled_checked += 1;
        }
        if inst.species == "grass_clump" && dist >= 1450.0 && inst.flatten >= 0.55 {
            outer_grass_flat += 1;
        }
    }
    assert!(felled_checked >= 50);
    assert!(
        min_dot > 0.99,
        "every felled tree must point radially away from origin: min_dot={min_dot}"
    );
    assert!(
        outer_grass_flat >= 15,
        "grass at ~1.5 km radius must flatten: {outer_grass_flat}"
    );

    // Binary and RON snapshot round-trip preserves exact aftermath digest.
    let snap = forest_a.snapshot();
    let bytes = snap.to_bytes();
    let from_bin = BlowdownForestSnapshot::from_bytes(&bytes).expect("bin decode");
    let ron = snap.to_ron_string().expect("ron encode");
    let from_ron = BlowdownForestSnapshot::from_ron_str(&ron).expect("ron decode");
    assert_eq!(from_bin, snap);
    assert_eq!(from_ron, snap);
}
