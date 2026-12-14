// SPDX-License-Identifier: MPL-2.0
//! Regression checks for foliage weather defects: each test pins a behavior the weather
//! implementation once got wrong.

use std::sync::Arc;

use regia_app::prelude::*;
use regia_render::foliage_dynamics::system::{FoliageClock, FoliageDynamicsRuntime, FoliageWeatherEvent};
use regia_render::foliage_dynamics::weather::{PlantBreaks, flaw_factor};
use regia_render::foliage_dynamics::{
    FoliageDynamics, FoliageDynamicsPlugin, FoliagePlantModel, PlantDynamics,
};
use regia_render::{Camera, SkinJoints};
use regia_scene::Transform;
use regia_scene::propagate::propagate_transforms;
use regia_scene::weather::SurfaceWeather;
use regia_scene::wind_field::WindField;

fn model() -> PlantDynamics {
    let bytes = include_bytes!("../../regia_agent/tests/fixtures/format-corpus/plantdyn-bin/v1.bin");
    let mut model = PlantDynamics::from_bytes(bytes).expect("cooked corpus plant");
    model.bones.last_mut().expect("leaf bone").mass_kg += 2.0;
    model.params.breakable = false;
    model
}

fn app(model: PlantDynamics) -> (App, Entity) {
    let mut app = App::new();
    app.add_systems(PostUpdate, propagate_transforms);
    app.add_plugins(FoliageDynamicsPlugin);
    app.insert_resource(FoliageClock {
        tick: 0,
        auto_advance: false,
        ..FoliageClock::default()
    });
    app.insert_resource(WindField {
        turbulence_override: Some(0.0),
        ..WindField::with_mean([10.0, 0.0])
    });
    app.world_mut().spawn((Transform::default(), Camera::default()));
    let plant = app
        .world_mut()
        .spawn((
            Transform::default(),
            FoliageDynamics::default(),
            FoliagePlantModel(Arc::new(model)),
        ))
        .id();
    (app, plant)
}

fn advance(app: &mut App, tick: u64) {
    app.world_mut().resource_mut::<FoliageClock>().tick = tick;
    app.update();
}

/// Spec 141 § 10.3: a previously detached child cannot become part of a later parent's
/// debris a second time. Across the breaks, the emitted bodies must conserve cooked mass.
#[test]
fn review_parent_break_does_not_duplicate_detached_child() {
    let model = model();
    let child = model.bones.len() - 1;
    let parent = usize::from(model.bones[child].parent);
    assert!(parent < child);
    let mut breaks = PlantBreaks::new(&model, flaw_factor(7, 9));
    let first = breaks.force_break(&model, child, 1).expect("child break");
    let second = breaks.force_break(&model, parent, 2).expect("parent break");
    let total: f32 = model.bones.iter().map(|b| b.mass_kg).sum();
    assert!(
        first.mass_kg + second.mass_kg <= total + 1e-5,
        "emitted {} kg from a {total} kg plant: child {:?}, parent {:?}",
        first.mass_kg + second.mass_kg,
        first.bones,
        second.bones,
    );
    assert!(
        first.bones.iter().all(|b| !second.bones.contains(b)),
        "a detached bone must not appear in two debris bodies"
    );
}

/// Spec 141 § 4.1 and § 10.1: changing the modal mass normalization while no simulation
/// tick elapses must preserve the displayed pose, rather than shrinking existing motion.
#[test]
fn review_wetness_retune_preserves_pose_without_a_tick() {
    let (mut app, plant) = app(model());
    for tick in 0..30 {
        advance(&mut app, tick);
    }
    assert!(app.world().resource::<FoliageDynamicsRuntime>().is_t1(plant));
    let before = app
        .world()
        .get::<SkinJoints>(plant)
        .expect("palette")
        .palette
        .clone();
    let q = app.world().resource::<FoliageDynamicsRuntime>().plant_q(plant);
    assert!(q.iter().any(|q| q.abs() > 1e-5), "moving plant");
    app.insert_resource(SurfaceWeather {
        wetness: 1.0,
        ..SurfaceWeather::DRY
    });
    app.update(); // Same fixed tick, no integration and no tier switch.
    let after = &app.world().get::<SkinJoints>(plant).expect("palette").palette;
    assert_eq!(after.len(), before.len(), "retuning keeps every bone");
    assert!(
        before
            .iter()
            .chain(after)
            .all(|m| m.m.iter().flatten().all(|v| v.is_finite()))
    );
    let jump = before
        .iter()
        .zip(after)
        .flat_map(|(a, b)| a.m.iter().flatten().zip(b.m.iter().flatten()))
        .map(|(a, b)| (a - b).abs())
        .fold(0.0f32, f32::max);
    assert!(jump < 1e-6, "retuning without a tick jumps the palette by {jump}");
}

/// Spec 141 § 4.1 / § 13: gameplay breaks are simulation-tick decisions. Grouping the
/// same four elapsed ticks into one render frame cannot change their bone or timestamp.
#[test]
fn review_storm_breaks_do_not_depend_on_render_frame_grouping() {
    let run = |grouped: bool| {
        let mut model = model();
        model.params.breakable = true;
        model.params.modulus_of_rupture_pa = 1.0;
        let (mut app, _) = app(model);
        app.insert_resource(WindField::with_mean([0.0, 0.0]));
        advance(&mut app, 0); // Register and promote in calm air on both runs.
        app.world_mut()
            .resource_mut::<FoliageDynamicsRuntime>()
            .take_weather_events();
        app.insert_resource(WindField {
            turbulence_override: Some(0.0),
            ..WindField::with_mean([10.0, 0.0])
        });
        if grouped {
            advance(&mut app, 4);
        } else {
            for tick in 1..=4 {
                advance(&mut app, tick);
            }
        }
        app.world_mut()
            .resource_mut::<FoliageDynamicsRuntime>()
            .take_weather_events()
            .into_iter()
            .filter_map(|e| match e {
                FoliageWeatherEvent::Break { debris, .. } => Some((debris.tick, debris.bone)),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let separate = run(false);
    let grouped = run(true);
    assert!(!separate.is_empty(), "the storm breaks a branch");
    assert_eq!(grouped, separate, "same fixed ticks, different render cadence");
}

/// Spec 141 § 10.1 / § 10.3: water on an already detached branch cannot keep loading
/// the surviving trunk. In calm air the bare, vertical root has no bending gravity load.
#[test]
fn review_detached_leaves_do_not_keep_loading_the_trunk() {
    use regia_asset_pipeline::plant_dynamics::{PlantMeshInput, RigBranch, RigBranches, build_rig, cook_rig};
    let branches = RigBranches {
        branches: vec![
            RigBranch {
                points: vec![[0.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
                radii: vec![0.02; 2],
                parent: None,
                level: None,
            },
            RigBranch {
                points: vec![[0.0, 1.0, 0.0], [1.0, 1.5, 0.0]],
                radii: vec![0.01; 2],
                parent: Some(0),
                level: None,
            },
        ],
        vertices: Vec::new(),
        fixed_joints: false,
    };
    let mut rig = build_rig(&branches, &PlantMeshInput::default(), 64).expect("branched rig");
    let child = rig
        .bones
        .iter()
        .position(|b| b.branch == 1)
        .expect("lateral base");
    for bone in rig.bones.iter_mut().filter(|b| b.branch == 1) {
        bone.leaf_area = 1.0;
        bone.leaf_drag_area = 0.5;
        bone.leaf_moment = std::array::from_fn(|a| 0.25 * (bone.pivot[a] + bone.tip[a]));
        bone.leaf_envelope = 0.1;
    }
    let preset = regia_render::foliage_dynamics::foliage_preset("shrub").expect("preset");
    let model = cook_rig(&rig, preset, &[], 8).expect("physical plant with lateral leaves");
    let run = |wetness| {
        let (mut app, plant) = app(model.clone());
        app.insert_resource(WindField::with_mean([0.0, 0.0]));
        advance(&mut app, 0);
        app.world_mut()
            .resource_mut::<FoliageDynamicsRuntime>()
            .break_bone(plant, child as u16, 0, ([0.0; 3], [0.0, 0.0, 0.0, 1.0]))
            .expect("detach the leaves");
        app.insert_resource(SurfaceWeather {
            wetness,
            ..SurfaceWeather::DRY
        });
        for tick in 1..=120 {
            advance(&mut app, tick);
        }
        app.world().get::<SkinJoints>(plant).expect("palette").palette[0]
    };
    let dry = run(0.0);
    let wet = run(1.0);
    assert!(
        dry.m
            .iter()
            .flatten()
            .chain(wet.m.iter().flatten())
            .all(|v| v.is_finite())
    );
    let bend = dry
        .m
        .iter()
        .flatten()
        .zip(wet.m.iter().flatten())
        .map(|(a, b)| (a - b).abs())
        .fold(0.0f32, f32::max);
    assert!(
        bend < 1e-6,
        "water on detached leaves bends the remaining trunk by {bend}"
    );
}

/// Spec 141 § 4.1 / § 10.2: snow shedding is a simulation-tick decision. Grouping four
/// elapsed ticks into one render frame must produce the same shed ticks, bones and final pose.
#[test]
fn review_snow_sheds_do_not_depend_on_render_frame_grouping() {
    let run = |grouped: bool| {
        let mut model = model();
        model.params.breakable = false;
        model.params.modulus_of_rupture_pa = 1.0;
        let (mut app, plant) = app(model);
        app.insert_resource(WindField::with_mean([0.0, 0.0]));
        app.insert_resource(SurfaceWeather {
            wetness: 0.0,
            snow_depth_m: 0.2,
            ..SurfaceWeather::DRY
        });
        advance(&mut app, 0);
        app.world_mut()
            .resource_mut::<FoliageDynamicsRuntime>()
            .take_weather_events();
        app.insert_resource(WindField {
            turbulence_override: Some(0.0),
            ..WindField::with_mean([10.0, 0.0])
        });
        if grouped {
            advance(&mut app, 4);
        } else {
            for tick in 1..=4 {
                advance(&mut app, tick);
            }
        }
        let sheds: Vec<(u64, u16)> = app
            .world_mut()
            .resource_mut::<FoliageDynamicsRuntime>()
            .take_weather_events()
            .into_iter()
            .filter_map(|e| match e {
                FoliageWeatherEvent::SnowShed { tick, bone, .. } => Some((tick, bone)),
                _ => None,
            })
            .collect();
        let palette = app
            .world()
            .get::<SkinJoints>(plant)
            .expect("palette")
            .palette
            .clone();
        (sheds, palette)
    };
    let (separate, sep_palette) = run(false);
    let (grouped, grp_palette) = run(true);
    assert!(!separate.is_empty(), "the storm sheds snow");
    assert_eq!(
        grouped, separate,
        "same fixed ticks, different render cadence for snow sheds"
    );
    let diff = sep_palette
        .iter()
        .zip(&grp_palette)
        .flat_map(|(a, b)| a.m.iter().flatten().zip(b.m.iter().flatten()))
        .map(|(a, b)| (a - b).abs())
        .fold(0.0f32, f32::max);
    assert!(
        diff < 1e-6,
        "snow shed frame grouping diverged the final pose by {diff}"
    );
}

/// Spec 141 § 10.2 / § 10.3: snow on an already detached branch cannot keep loading the
/// surviving trunk or emit sheds for detached bones.
#[test]
fn review_detached_branch_snow_does_not_load_or_shed() {
    use regia_asset_pipeline::plant_dynamics::{PlantMeshInput, RigBranch, RigBranches, build_rig, cook_rig};
    let branches = RigBranches {
        branches: vec![
            RigBranch {
                points: vec![[0.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
                radii: vec![0.02; 2],
                parent: None,
                level: None,
            },
            RigBranch {
                points: vec![[0.0, 1.0, 0.0], [1.0, 1.5, 0.0]],
                radii: vec![0.01; 2],
                parent: Some(0),
                level: None,
            },
        ],
        vertices: Vec::new(),
        fixed_joints: false,
    };
    let mut rig = build_rig(&branches, &PlantMeshInput::default(), 64).expect("branched rig");
    let child = rig
        .bones
        .iter()
        .position(|b| b.branch == 1)
        .expect("lateral base");
    for bone in rig.bones.iter_mut().filter(|b| b.branch == 1) {
        bone.leaf_area = 1.0;
        bone.leaf_drag_area = 0.5;
        bone.leaf_moment = std::array::from_fn(|a| 0.25 * (bone.pivot[a] + bone.tip[a]));
        bone.leaf_envelope = 0.1;
    }
    let preset = regia_render::foliage_dynamics::foliage_preset("shrub").expect("preset");
    let model = cook_rig(&rig, preset, &[], 8).expect("physical plant with lateral leaves");
    let run = |snow_depth_m| {
        let (mut app, plant) = app(model.clone());
        app.insert_resource(WindField::with_mean([0.0, 0.0]));
        advance(&mut app, 0);
        app.world_mut()
            .resource_mut::<FoliageDynamicsRuntime>()
            .break_bone(plant, child as u16, 0, ([0.0; 3], [0.0, 0.0, 0.0, 1.0]))
            .expect("detach the lateral");
        app.insert_resource(SurfaceWeather {
            snow_depth_m,
            ..SurfaceWeather::DRY
        });
        for tick in 1..=120 {
            advance(&mut app, tick);
        }
        let hidden = app
            .world()
            .resource::<FoliageDynamicsRuntime>()
            .hidden_bones(plant);
        let detached_sheds: Vec<u16> = app
            .world_mut()
            .resource_mut::<FoliageDynamicsRuntime>()
            .take_weather_events()
            .into_iter()
            .filter_map(|e| match e {
                FoliageWeatherEvent::SnowShed { bone, .. } if hidden.contains(&bone) => Some(bone),
                _ => None,
            })
            .collect();
        let root_pose = app.world().get::<SkinJoints>(plant).expect("palette").palette[0];
        (root_pose, detached_sheds)
    };
    let (dry, _) = run(0.0);
    let (snowy, detached_sheds) = run(0.2);
    assert!(
        detached_sheds.is_empty(),
        "detached bones emitted snow sheds: {detached_sheds:?}"
    );
    let bend = dry
        .m
        .iter()
        .flatten()
        .zip(snowy.m.iter().flatten())
        .map(|(a, b)| (a - b).abs())
        .fold(0.0f32, f32::max);
    assert!(
        bend < 1e-6,
        "snow on detached lateral bends the remaining trunk by {bend}"
    );
}

/// Detaching leafy bones before wetting the scene must not lower the surviving trunk's modal
/// frequencies by the detached leaves' water mass.
#[test]
fn ff_broken_plant_wet_frequency_excludes_hidden_bones() {
    let m = model();
    let leaf_bone = (m.bones.len() - 1) as u16;

    let (mut intact_app, intact_plant) = app(m.clone());
    intact_app.insert_resource(WindField::with_mean([0.0, 0.0]));
    advance(&mut intact_app, 1);
    let dry_omega = intact_app
        .world()
        .resource::<FoliageDynamicsRuntime>()
        .plant_omega(intact_plant);
    intact_app.insert_resource(SurfaceWeather {
        wetness: 1.0,
        ..SurfaceWeather::DRY
    });
    advance(&mut intact_app, 2);
    let intact_wet_omega = intact_app
        .world()
        .resource::<FoliageDynamicsRuntime>()
        .plant_omega(intact_plant);

    let (mut broken_app, broken_plant) = app(m);
    broken_app.insert_resource(WindField::with_mean([0.0, 0.0]));
    advance(&mut broken_app, 1);
    broken_app
        .world_mut()
        .resource_mut::<FoliageDynamicsRuntime>()
        .break_bone(broken_plant, leaf_bone, 1, ([0.0; 3], [0.0, 0.0, 0.0, 1.0]))
        .expect("break leaf bone");
    broken_app.insert_resource(SurfaceWeather {
        wetness: 1.0,
        ..SurfaceWeather::DRY
    });
    advance(&mut broken_app, 2);
    let broken_wet_omega = broken_app
        .world()
        .resource::<FoliageDynamicsRuntime>()
        .plant_omega(broken_plant);

    assert!(
        intact_wet_omega[0] < dry_omega[0] - 1e-3,
        "intact wet plant frequency must drop under leaf water mass: dry={} wet={}",
        dry_omega[0],
        intact_wet_omega[0]
    );
    assert!(
        broken_wet_omega[0] > intact_wet_omega[0] + 1e-3,
        "broken plant without detached leaf bone must not keep that leaf's frequency drop: \
         intact_wet={} broken_wet={} dry={}",
        intact_wet_omega[0],
        broken_wet_omega[0],
        dry_omega[0]
    );
}
