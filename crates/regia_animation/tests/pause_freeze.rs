// SPDX-License-Identifier: MPL-2.0
//! The gameplay pause freezes animation (ADR-10105): a rig mid-motion (a falling spring chain over
//! a playing animator) keeps every joint's global matrix and its skin palette bit for bit across
//! 300 paused frames, and after the pause the pose is the one a never-paused rig has after the same
//! number of unpaused frames.

use std::sync::Arc;

use regia_animation::prelude::*;
use regia_animation::skeleton::LocalBind;
use regia_animation::spring::{SpringChain, SpringCollider};
use regia_animation::{ColliderShape, JointGlobals};
use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_scene::Transform;

fn rope() -> Skeleton {
    let names: Vec<String> = ["anchor", "c0", "c1", "c2"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let binds = (0..4)
        .map(|i| LocalBind {
            translation: if i == 0 { Vec3::ZERO } else { Vec3::X },
            ..LocalBind::default()
        })
        .collect();
    Skeleton::from_local_bind(names, vec![None, Some(0), Some(1), Some(2)], binds).expect("valid skeleton")
}

fn app_with_rig(springs: Option<SpringBones>) -> (App, Entity, Vec<Entity>) {
    let mut app = App::new();
    app.add_plugins((regia_app::MinimalPlugins, AnimationPlugin));
    app.insert_resource(regia_app::TimeUpdateStrategy::ManualDuration(
        std::time::Duration::from_micros(16_667),
    ));
    let skeleton = Arc::new(rope());
    let rig = app.world_mut().spawn(Transform::default()).id();
    let binding = regia_animation::components::spawn_skeleton(app.world_mut(), skeleton);
    let joints = binding.joints.clone();
    app.world_mut().entity_mut(rig).insert(binding);
    app.world_mut().entity_mut(rig).insert(Animator::single(
        regia_animation::AnimationClip::empty("hold", 1.0),
        true,
    ));
    if let Some(springs) = springs {
        app.world_mut().entity_mut(rig).insert(springs);
    }
    (app, rig, joints)
}

fn setup(stiffness: f32) -> SpringBoneSetup {
    SpringBoneSetup {
        chains: vec![SpringChain {
            name: "rope".into(),
            joints: vec!["c0".into(), "c1".into(), "c2".into()],
            stiffness,
            damping: 0.15,
            gravity_power: 9.81,
            hit_radius: 0.02,
            colliders: vec!["post".into()],
            ..SpringChain::default()
        }],
        colliders: vec![SpringCollider {
            name: "post".into(),
            joint: "anchor".into(),
            offset: Vec3::new(1.0, -1.4, 0.0),
            shape: ColliderShape::Capsule {
                radius: 0.2,
                tail: Vec3::new(1.0, -3.0, 0.0),
            },
        }],
        ..SpringBoneSetup::default()
    }
}

fn pose_bits(app: &App, rig: Entity) -> Vec<u32> {
    let globals = &app.world().get::<JointGlobals>(rig).expect("globals").globals;
    let palette = &app.world().get::<SkinPalette>(rig).expect("palette").matrices;
    globals
        .iter()
        .chain(palette.iter())
        .flat_map(|m| m.to_cols_array())
        .map(f32::to_bits)
        .collect()
}

#[test]
fn a_paused_rig_holds_its_pose_and_resumes_where_it_stopped() {
    const BEFORE: usize = 20;
    const AFTER: usize = 30;
    let (mut app, rig, _) = app_with_rig(Some(SpringBones::new(setup(0.0))));
    for _ in 0..BEFORE {
        app.update();
    }
    let moving = pose_bits(&app, rig);
    app.update();
    assert_ne!(pose_bits(&app, rig), moving, "the chain is still falling");
    app.world_mut().resource_mut::<Time>().paused = true;
    app.update();
    let held = pose_bits(&app, rig);
    for frame in 1..=300 {
        app.update();
        assert_eq!(pose_bits(&app, rig), held, "paused frame {frame}: the pose moved");
    }
    app.world_mut().resource_mut::<Time>().paused = false;
    for _ in 0..AFTER {
        app.update();
    }
    let (mut control, control_rig, _) = app_with_rig(Some(SpringBones::new(setup(0.0))));
    for _ in 0..BEFORE + 1 + AFTER {
        control.update();
    }
    assert_eq!(
        pose_bits(&app, rig),
        pose_bits(&control, control_rig),
        "after the pause the pose is where a never-paused rig is"
    );
}

/// Stairs along −Z (0.18 m rise, 0.28 m run from s = 0.5, s = −z), flat before them.
struct Stairs;

impl regia_animation::foot_ik::GroundProbe for Stairs {
    fn probe(
        &self,
        from: Vec3,
        down: Vec3,
        max_distance: f32,
        _ignore: Entity,
    ) -> Option<regia_animation::foot_ik::GroundHit> {
        let s = -from.z - 0.5;
        let y = if s < 0.0 {
            0.0
        } else {
            0.18 * ((s / 0.28).floor() + 1.0)
        };
        let depth = from.y - y;
        (down == Vec3::NEG_Y && (0.0..=max_distance).contains(&depth)).then(|| {
            regia_animation::foot_ik::GroundHit {
                point: Vec3::new(from.x, y, from.z),
                normal: Vec3::Y,
            }
        })
    }
}

/// The demo humanoid playing its walk in place with heel-and-toe `FootPlacement`, its root moved
/// up the `Stairs` by [`walk_to`].
fn biped_app() -> (App, Entity) {
    use regia_animation::demo_rig::{
        DemoGait, DemoRig, RigNaming, demo_humanoid, demo_in_place, demo_locomotion,
    };
    use regia_animation::foot_ik::{FootLegDesc, FootPlacement, FootShapeSettings, GroundProbes};
    let skeleton = Arc::new(
        demo_humanoid(&DemoRig {
            naming: RigNaming::Game,
            ..DemoRig::default()
        })
        .expect("demo rig"),
    );
    let gait = DemoGait::standard()
        .into_iter()
        .find(|gait| gait.name == "walk")
        .expect("walk");
    let clip = demo_in_place(
        &demo_locomotion(&skeleton, std::slice::from_ref(&gait))
            .pop()
            .expect("walk clip"),
    );
    let mut placement = FootPlacement::default();
    placement.legs = ["l", "r"]
        .map(|side| FootLegDesc {
            hip: format!("thigh_{side}"),
            knee: format!("calf_{side}"),
            ankle: format!("foot_{side}"),
            toe: Some(format!("ball_{side}")),
            pole_offset: Vec3::ZERO,
        })
        .to_vec();
    placement.foot_shape = Some(FootShapeSettings::default());
    let mut app = App::new();
    app.add_plugins((regia_app::MinimalPlugins, AnimationPlugin));
    app.insert_resource(regia_app::TimeUpdateStrategy::ManualDuration(
        std::time::Duration::from_micros(16_667),
    ));
    app.insert_resource(GroundProbes::new(Stairs));
    let binding = regia_animation::components::spawn_skeleton(app.world_mut(), skeleton);
    let rig = app
        .world_mut()
        .spawn((
            Transform::default(),
            binding,
            Animator::single(clip, true),
            placement,
        ))
        .id();
    (app, rig)
}

/// Puts the rig where the walk is on timed frame `frame` (1.3 m/s along −Z, the root on the line
/// through the tread middles).
fn walk_to(app: &mut App, rig: Entity, frame: u32) {
    let s = 1.3 * frame as f32 / 60.0;
    let y = (0.18 * ((s - 0.5) / 0.28 + 0.5)).max(0.0);
    app.world_mut()
        .get_mut::<Transform>(rig)
        .expect("transform")
        .translation = Vec3::new(0.0, y, -s);
}

fn plant_bits(app: &App, rig: Entity) -> Vec<u32> {
    let globals = &app.world().get::<JointGlobals>(rig).expect("globals").globals;
    let report = app
        .world()
        .get::<regia_animation::foot_ik::FootPlantReport>(rig)
        .expect("FootPlantReport");
    let mut bits: Vec<u32> = globals
        .iter()
        .flat_map(|m| m.to_cols_array())
        .map(f32::to_bits)
        .collect();
    bits.extend([report.weight, report.pelvis_offset].map(f32::to_bits));
    for list in [
        &report.planted,
        &report.lock,
        &report.slide,
        &report.heel_gap,
        &report.toe_gap,
    ] {
        bits.extend(list.iter().map(|v| v.to_bits()));
    }
    bits
}

/// Every timed frame's pose and plant report of a biped walking up the `Stairs` for `frames`
/// timed frames, with `paused(frame)` paused frames run before timed frame `frame`; also checks
/// that every paused frame of one pause after the first shows the same pose and report.
fn climb(frames: u32, paused: impl Fn(u32) -> u32) -> Vec<Vec<u32>> {
    let (mut app, rig) = biped_app();
    let mut timed = Vec::new();
    for frame in 0..frames {
        let pause = paused(frame);
        if pause > 0 {
            app.world_mut().resource_mut::<Time>().paused = true;
            app.update();
            let held = plant_bits(&app, rig);
            for k in 1..pause {
                app.update();
                assert_eq!(
                    plant_bits(&app, rig),
                    held,
                    "paused frame {k} before frame {frame}: the feet moved"
                );
            }
            app.world_mut().resource_mut::<Time>().paused = false;
        }
        walk_to(&mut app, rig, frame);
        app.update();
        timed.push(plant_bits(&app, rig));
    }
    timed
}

/// The pause holds a foot-placed rig too (v08-po-m2-01): a biped walking up stairs with
/// heel-and-toe `FootPlacement` keeps its pose and plant report bit for bit across paused frames,
/// and every timed frame is the one a never-paused rig has, whether the pauses are short and
/// frequent (as an agent's calls leave them) or one long pause mid-climb. Each paused frame used to
/// be one more step of the planter's catch-up (the pelvis drop for a planted heel, the ground
/// slew), so the rig went on from somewhere else, by an amount that depended on how many paused
/// frames ran.
#[test]
fn a_paused_foot_placed_rig_holds_and_resumes_where_it_stopped() {
    const FRAMES: u32 = 120;
    let never = climb(FRAMES, |_| 0);
    let agent_like = climb(FRAMES, |frame| (frame * 7 + 3) % 4);
    let long = climb(FRAMES, |frame| if frame == 50 { 30 } else { 0 });
    for (frame, expected) in never.iter().enumerate() {
        assert_eq!(
            &agent_like[frame], expected,
            "short pauses: timed frame {frame} differs"
        );
        assert_eq!(
            &long[frame], expected,
            "a long pause: timed frame {frame} differs"
        );
    }
}
