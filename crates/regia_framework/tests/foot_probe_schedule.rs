// SPDX-License-Identifier: MPL-2.0
//! KI-AN-004b: `PostUpdate` pose-mode foot placement probes the physics world only inside an
//! exclusive window ordered after `regia_physics` `PostUpdate` writers and cleared before
//! non-exclusive `apply_animation`.
//!
//! Its own test binary: `PhysicsGroundProbe` reads a process-wide pointer published for one
//! schedule window, so no other test may publish or clear it while this one runs.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use regia_animation::clip::AnimationClip;
use regia_animation::components::spawn_skeleton;
use regia_animation::demo_rig::{
    DemoGait, DemoRig, RigNaming, demo_humanoid, demo_in_place, demo_locomotion,
};
use regia_animation::foot_ik::{FootLegDesc, FootPlacement, FootPlantReport, GroundProbe};
use regia_animation::gait::{
    FootMode, GaitParams, GaitPatternSet, GaitPosture, GaitState, MAX_LEGS, TRIPOD_LEGS, leg_array,
};
use regia_animation::gait_rig::{GaitControls, GaitLeg, GaitRig, GaitRigMode, GaitRigStatus};
use regia_animation::skeleton::LocalBind;
use regia_animation::{AnimationPlugin, Animator, Skeleton};
use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_framework::character::CharacterPlugin;
use regia_framework::foot_probe::{PhysicsGroundProbe, clear_physics_probe, publish_physics_probe};
use regia_physics::{
    Collider, ColliderShape, PhysicsPlugin, PhysicsPostUpdateWriters, PhysicsWorld, RigidBody,
};
use regia_scene::Transform;

fn demo_walk_rig(world: &mut World) -> Entity {
    let skeleton = Arc::new(
        demo_humanoid(&DemoRig {
            naming: RigNaming::Game,
            ..DemoRig::default()
        })
        .expect("demo humanoid"),
    );
    let gait = DemoGait::standard()
        .into_iter()
        .find(|gait| gait.name == "walk")
        .expect("walk gait");
    let clip = demo_in_place(
        &demo_locomotion(&skeleton, std::slice::from_ref(&gait))
            .pop()
            .expect("walk clip"),
    );
    let mut placement = FootPlacement::default();
    placement.legs = vec![
        FootLegDesc {
            hip: "thigh_l".into(),
            knee: "calf_l".into(),
            ankle: "foot_l".into(),
            toe: Some("ball_l".into()),
            pole_offset: Vec3::ZERO,
        },
        FootLegDesc {
            hip: "thigh_r".into(),
            knee: "calf_r".into(),
            ankle: "foot_r".into(),
            toe: Some("ball_r".into()),
            pole_offset: Vec3::ZERO,
        },
    ];
    let animator = Animator::single(clip, true);
    let binding = spawn_skeleton(world, skeleton);
    world
        .spawn((Transform::default(), binding, animator, placement))
        .id()
}

fn spawn_floor(world: &mut World) {
    world.spawn((
        Transform::from_translation(Vec3::new(0.0, -0.5, 0.0)),
        RigidBody::static_body(),
        Collider {
            shape: ColliderShape::Box {
                half_extents: Vec3::new(10.0, 0.5, 10.0),
            },
            ..Collider::default()
        },
    ));
}

static SERIAL: Mutex<()> = Mutex::new(());

#[test]
fn pose_mode_probe_window_closes_before_apply_animation() {
    let _guard = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    let mut fixed = regia_app::FixedTime::default();
    fixed.hz = 60.0;
    app.insert_resource(fixed);
    app.add_plugins((MinimalPlugins, PhysicsPlugin, AnimationPlugin, CharacterPlugin));
    spawn_floor(app.world_mut());
    let rig = demo_walk_rig(app.world_mut());

    // An unordered `ResMut<PhysicsWorld>` `PostUpdate` system: must never run concurrently with
    // the pose-mode physics probe because `prepare_pose_foot_placement` is exclusive and
    // `clear_physics_probe` runs before non-exclusive `apply_animation`.
    let unordered_runs: Arc<Mutex<u32>> = Arc::new(Mutex::new(0));
    let runs_out = unordered_runs.clone();
    let unordered_writer = move |mut physics: Option<ResMut<PhysicsWorld>>| {
        if let Some(ref mut pw) = physics {
            let _ = pw.fixed_elapsed_secs();
        }
        *runs_out.lock().unwrap_or_else(|p| p.into_inner()) += 1;
    };
    app.add_systems(PostUpdate, unordered_writer);

    // The published pointer must already be cleared before non-exclusive `apply_animation` runs,
    // so an unordered `ResMut<PhysicsWorld>` `PostUpdate` system cannot race with it.
    let probe_before_apply: Arc<Mutex<Option<bool>>> = Arc::new(Mutex::new(None));
    let out = probe_before_apply.clone();
    let check_closed = move || {
        let hit = PhysicsGroundProbe.probe(Vec3::new(0.0, 0.6, 0.0), Vec3::NEG_Y, 1.2, Entity::PLACEHOLDER);
        *out.lock().unwrap_or_else(|p| p.into_inner()) = Some(hit.is_some());
    };
    app.add_systems(
        PostUpdate,
        check_closed
            .after(clear_physics_probe)
            .before(regia_animation::systems::apply_animation),
    );

    for _ in 0..20 {
        app.update();
    }

    assert_eq!(
        *unordered_runs.lock().unwrap_or_else(|p| p.into_inner()),
        20,
        "unordered PostUpdate PhysicsWorld writer ran every frame"
    );
    assert_eq!(
        *probe_before_apply.lock().unwrap_or_else(|p| p.into_inner()),
        Some(false),
        "physics probe pointer must be cleared before apply_animation runs"
    );
    let report = app
        .world()
        .get::<FootPlantReport>(rig)
        .expect("pose-mode FootPlantReport");
    assert!(
        report.weight > 0.5,
        "pose-mode foot placement still plants on the physics floor, weight={}",
        report.weight
    );
}

#[test]
fn physics_post_update_writers_run_before_publish_physics_probe() {
    let _guard = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    let mut fixed = regia_app::FixedTime::default();
    fixed.hz = 60.0;
    app.insert_resource(fixed);
    app.add_plugins((MinimalPlugins, PhysicsPlugin, AnimationPlugin, CharacterPlugin));
    spawn_floor(app.world_mut());

    // Any `PostUpdate` writer that joins `PhysicsPostUpdateWriters` must finish before
    // `publish_physics_probe` opens the probe window.
    let order: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
    let order_writer = order.clone();
    let order_after_publish = order.clone();
    let writer = move |mut physics: Option<ResMut<PhysicsWorld>>| {
        if let Some(ref mut pw) = physics {
            let _ = pw.fixed_elapsed_secs();
        }
        order_writer
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push("writer");
    };
    let after_publish = move || {
        order_after_publish
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push("after_publish");
    };
    app.add_systems(PostUpdate, writer.in_set(PhysicsPostUpdateWriters));
    app.add_systems(
        PostUpdate,
        after_publish
            .after(publish_physics_probe)
            .before(clear_physics_probe),
    );

    for _ in 0..4 {
        app.update();
    }

    let recorded = order.lock().unwrap_or_else(|p| p.into_inner()).clone();
    assert_eq!(
        recorded,
        vec![
            "writer",
            "after_publish",
            "writer",
            "after_publish",
            "writer",
            "after_publish",
            "writer",
            "after_publish",
        ],
        "PhysicsPostUpdateWriters must always complete before publish_physics_probe"
    );
}

const GAIT_BODY_HEIGHT: f32 = 0.5;
const GAIT_PAIR_Z: [f32; 3] = [-0.5, 0.0, 0.5];

fn spawn_floor_at(world: &mut World, top_y: f32) {
    world.spawn((
        Transform::from_translation(Vec3::new(0.0, top_y - 0.5, 0.0)),
        RigidBody::static_body(),
        Collider {
            shape: ColliderShape::Box {
                half_extents: Vec3::new(10.0, 0.5, 10.0),
            },
            ..Collider::default()
        },
    ));
}

fn hexapod_skeleton() -> Arc<Skeleton> {
    let mut names = vec!["root".to_string(), "body".to_string()];
    let mut parents = vec![None, Some(0)];
    let mut binds = vec![
        LocalBind::default(),
        LocalBind {
            translation: Vec3::new(0.0, GAIT_BODY_HEIGHT, 0.0),
            ..LocalBind::default()
        },
    ];
    for leg in 0..TRIPOD_LEGS {
        let side = if leg.is_multiple_of(2) { -1.0 } else { 1.0 };
        let z = GAIT_PAIR_Z[leg / 2];
        let hip_idx = names.len() as u32;
        names.push(format!("hip{leg}"));
        parents.push(Some(1));
        binds.push(LocalBind {
            translation: Vec3::new(side * 0.25, 0.0, z),
            ..LocalBind::default()
        });
        let knee_idx = names.len() as u32;
        names.push(format!("knee{leg}"));
        parents.push(Some(hip_idx));
        binds.push(LocalBind {
            translation: Vec3::new(side * 0.2, 0.15, 0.0),
            ..LocalBind::default()
        });
        names.push(format!("foot{leg}"));
        parents.push(Some(knee_idx));
        binds.push(LocalBind {
            translation: Vec3::new(side * 0.15, -0.65, 0.0),
            ..LocalBind::default()
        });
    }
    Arc::new(Skeleton::from_local_bind(names, parents, binds).expect("hexapod skeleton"))
}

fn hexapod_gait_params() -> GaitParams {
    GaitParams {
        forward_speed: 0.6,
        reverse_speed: 0.3,
        strafe_speed: 0.3,
        acceleration: 2.0,
        step_length: 0.3,
        clearance: GAIT_BODY_HEIGHT,
        swing_lift: 0.1,
        max_slope: 1.5,
        idle_speed: 0.02,
        max_yaw_rate: 0.8,
        hip_offsets: leg_array([[0.0; 2]; TRIPOD_LEGS], [0.0; 2]),
        settle_distance: 0.05,
        settle_period: 0.3,
        turn_step_distance: 0.1,
        turn_step_angle: 0.35,
        ground_band: 0.6,
        foothold_candidates: 0,
        foothold_spacing: 0.2,
        max_reach: [f32::INFINITY; MAX_LEGS],
        hang_drop: 0.2,
        patterns: GaitPatternSet::tripod(),
        posture: GaitPosture::UPRIGHT,
    }
}

fn hexapod_gait_legs() -> Vec<GaitLeg> {
    (0..TRIPOD_LEGS)
        .map(|i| GaitLeg::new(format!("hip{i}"), format!("foot{i}")))
        .collect()
}

fn post_update_system_names(app: &mut App) -> Vec<String> {
    app.world_mut().schedule_scope(PostUpdate, |world, schedule| {
        schedule.initialize(world).expect("PostUpdate schedule builds");
        schedule
            .systems()
            .expect("PostUpdate systems initialized")
            .map(|(_, system)| system.name().to_string())
            .collect()
    })
}

fn system_positions(names: &[String], suffix: &str) -> Vec<usize> {
    names
        .iter()
        .enumerate()
        .filter_map(|(idx, name)| (name == suffix || name.ends_with(&format!("::{suffix}"))).then_some(idx))
        .collect()
}

fn assert_gait_step_precedes_prepare_and_clear(app: &mut App, label: &str) -> Vec<String> {
    let names = post_update_system_names(app);
    let publish_pos = system_positions(&names, "publish_physics_probe");
    let step_pos = system_positions(&names, "step_gait_rigs");
    let prepare_pos = system_positions(&names, "prepare_pose_foot_placement");
    let clear_pos = system_positions(&names, "clear_physics_probe");
    let apply_pos = system_positions(&names, "apply_animation");
    assert_eq!(publish_pos.len(), 1, "{label}: publish_physics_probe");
    assert_eq!(
        step_pos.len(),
        1,
        "{label}: step_gait_rigs must be registered once, found {step_pos:?}"
    );
    assert_eq!(prepare_pos.len(), 1, "{label}: prepare_pose_foot_placement");
    assert_eq!(clear_pos.len(), 1, "{label}: clear_physics_probe");
    assert_eq!(apply_pos.len(), 1, "{label}: apply_animation");
    assert!(
        publish_pos[0] < step_pos[0],
        "{label}: publish_physics_probe ({}) must run before step_gait_rigs ({})",
        publish_pos[0],
        step_pos[0]
    );
    assert!(
        step_pos[0] < prepare_pos[0],
        "{label}: step_gait_rigs ({}) must run before prepare_pose_foot_placement ({})",
        step_pos[0],
        prepare_pos[0]
    );
    assert!(
        prepare_pos[0] < clear_pos[0],
        "{label}: prepare_pose_foot_placement ({}) must run before clear_physics_probe ({})",
        prepare_pos[0],
        clear_pos[0]
    );
    assert!(
        clear_pos[0] < apply_pos[0],
        "{label}: clear_physics_probe ({}) must run before apply_animation ({})",
        clear_pos[0],
        apply_pos[0]
    );
    names
}

fn new_schedule_app() -> App {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    let mut fixed = regia_app::FixedTime::default();
    fixed.hz = 60.0;
    app.insert_resource(fixed);
    app.add_plugins((MinimalPlugins, PhysicsPlugin, AnimationPlugin, CharacterPlugin));
    app
}

#[test]
fn gait_rig_steps_before_prepare_and_clear_over_physics_floor() {
    let _guard = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let mut probe_check = new_schedule_app();
    let ambiguities = probe_check.ambiguity_report();
    assert!(
        ambiguities.build_errors.is_empty(),
        "PostUpdate build errors: {:?}",
        ambiguities.build_errors
    );
    let post_update = ambiguities
        .schedules
        .iter()
        .find(|s| s.schedule == "PostUpdate")
        .expect("PostUpdate schedule in ambiguity report");
    let has_step_prepare_ambiguity = post_update.pairs.iter().any(|p| {
        (p.a.contains("step_gait_rigs") && p.b.contains("prepare_pose_foot_placement"))
            || (p.a.contains("prepare_pose_foot_placement") && p.b.contains("step_gait_rigs"))
    });
    assert!(
        !has_step_prepare_ambiguity,
        "step_gait_rigs and prepare_pose_foot_placement must have a schedule ordering edge"
    );

    // Every shuffled topological order must place `step_gait_rigs` before
    // `prepare_pose_foot_placement`, which precedes `clear_physics_probe` and `apply_animation`.
    for seed in 0..32_u64 {
        let mut app = new_schedule_app();
        app.shuffle_schedules(seed);
        assert_gait_step_precedes_prepare_and_clear(&mut app, &format!("seed {seed}"));
    }

    // Live `GaitRig` over an elevated physics floor (top at y = 0.2): on every shuffled seed,
    // `publish_physics_probe` precedes `step_gait_rigs`, the probe hits the floor before
    // `clear_physics_probe`, misses after it, and the gait rig plants all feet on the floor
    // instead of hanging them.
    let floor_top = 0.2_f32;
    for seed in 0..64_u64 {
        let mut app = new_schedule_app();
        spawn_floor_at(app.world_mut(), floor_top);
        let skeleton = hexapod_skeleton();
        let binding = spawn_skeleton(app.world_mut(), skeleton);
        let animator = Animator::single(AnimationClip::empty("still", 1.0), true);
        let gait_rig = GaitRig::new(hexapod_gait_params(), hexapod_gait_legs())
            .with_body("body")
            .with_mode(GaitRigMode::Driven);
        let rig = app
            .world_mut()
            .spawn((
                Transform::from_translation(Vec3::new(0.0, floor_top, 0.0)),
                binding,
                animator,
                gait_rig,
            ))
            .id();

        let hit_before_clear: Arc<Mutex<Option<f32>>> = Arc::new(Mutex::new(None));
        let hit_after_clear: Arc<Mutex<Option<f32>>> = Arc::new(Mutex::new(None));
        let before_out = hit_before_clear.clone();
        let after_out = hit_after_clear.clone();
        let probe_before = move || {
            let hit = PhysicsGroundProbe.probe(
                Vec3::new(0.0, floor_top + 0.6, 0.0),
                Vec3::NEG_Y,
                1.5,
                Entity::PLACEHOLDER,
            );
            *before_out.lock().unwrap_or_else(|p| p.into_inner()) = hit.map(|h| h.point.y);
        };
        let probe_after = move || {
            let hit = PhysicsGroundProbe.probe(
                Vec3::new(0.0, floor_top + 0.6, 0.0),
                Vec3::NEG_Y,
                1.5,
                Entity::PLACEHOLDER,
            );
            *after_out.lock().unwrap_or_else(|p| p.into_inner()) = hit.map(|h| h.point.y);
        };
        app.add_systems(
            PostUpdate,
            probe_before
                .after(publish_physics_probe)
                .before(clear_physics_probe),
        );
        app.add_systems(
            PostUpdate,
            probe_after
                .after(clear_physics_probe)
                .before(regia_animation::systems::apply_animation),
        );
        app.shuffle_schedules(seed);
        assert_gait_step_precedes_prepare_and_clear(&mut app, &format!("live gait_rig seed {seed}"));

        for _ in 0..20 {
            app.update();
        }

        let before_y = *hit_before_clear.lock().unwrap_or_else(|p| p.into_inner());
        let after_y = *hit_after_clear.lock().unwrap_or_else(|p| p.into_inner());
        assert!(
            before_y.is_some_and(|y| (y - floor_top).abs() < 1.0e-3),
            "physics probe must hit the floor at y={floor_top} before clear_physics_probe, got {before_y:?}"
        );
        assert_eq!(after_y, None, "physics probe must miss after clear_physics_probe");

        let status = app.world().get::<GaitRigStatus>(rig).expect("GaitRigStatus");
        assert!(status.probe_installed, "PhysicsGroundProbe installed");
        assert_eq!(status.step_errors, 0, "no gait step errors");

        let state = app.world().get::<GaitState>(rig).expect("GaitState");
        for (i, foot) in state.feet.iter().take(TRIPOD_LEGS).enumerate() {
            assert_ne!(
                state.foot_modes[i],
                FootMode::Hanging,
                "leg {i} must plant on the physics floor rather than hanging"
            );
            assert!(foot.planted, "leg {i} must be planted on the physics floor");
            assert!(
                (foot.position[1] - floor_top).abs() < 0.02,
                "leg {i} planted at y={}, expected floor_top={floor_top}",
                foot.position[1]
            );
        }
    }
}

#[test]
fn integrating_gait_rig_updates_transform_before_pose_foot_placement() {
    let _guard = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    for seed in 0..16_u64 {
        let mut app = new_schedule_app();
        spawn_floor_at(app.world_mut(), 0.0);
        let skeleton = hexapod_skeleton();
        let binding = spawn_skeleton(app.world_mut(), skeleton);
        let animator = Animator::single(AnimationClip::empty("still", 1.0), true);
        let gait_rig = GaitRig::new(hexapod_gait_params(), hexapod_gait_legs())
            .with_body("body")
            .with_mode(GaitRigMode::Integrating);
        let mut placement = FootPlacement::default();
        placement.legs = vec![
            FootLegDesc {
                hip: "hip0".into(),
                knee: "knee0".into(),
                ankle: "foot0".into(),
                toe: None,
                pole_offset: Vec3::ZERO,
            },
            FootLegDesc {
                hip: "hip1".into(),
                knee: "knee1".into(),
                ankle: "foot1".into(),
                toe: None,
                pole_offset: Vec3::ZERO,
            },
        ];
        let rig = app
            .world_mut()
            .spawn((
                Transform::default(),
                binding,
                animator,
                gait_rig,
                GaitControls {
                    forward: 1.0,
                    ..GaitControls::default()
                },
                placement,
            ))
            .id();

        let after_prepare_pos: Arc<Mutex<Option<Vec3>>> = Arc::new(Mutex::new(None));
        let pos_out = after_prepare_pos.clone();
        let capture_after_prepare = move |transforms: Query<&Transform>| {
            if let Ok(t) = transforms.get(rig) {
                *pos_out.lock().unwrap_or_else(|p| p.into_inner()) = Some(t.translation);
            }
        };
        app.add_systems(
            PostUpdate,
            capture_after_prepare
                .after(regia_animation::systems::prepare_pose_foot_placement)
                .before(regia_animation::systems::apply_animation),
        );

        app.shuffle_schedules(seed);
        assert_gait_step_precedes_prepare_and_clear(&mut app, &format!("integrating seed {seed}"));

        for frame in 0..15 {
            app.update();
            let planned_at = after_prepare_pos
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .expect("capture_after_prepare ran");
            let final_pos = app.world().get::<Transform>(rig).expect("Transform").translation;
            assert_eq!(
                planned_at, final_pos,
                "seed {seed} frame {frame}: step_gait_rigs moved Transform after prepare_pose_foot_placement"
            );
        }

        let moved = app.world().get::<Transform>(rig).expect("Transform").translation;
        assert!(
            moved.z.abs() > 0.05,
            "seed {seed}: integrating GaitRig should move forward, translation={moved:?}"
        );
        let report = app
            .world()
            .get::<FootPlantReport>(rig)
            .expect("pose-mode FootPlantReport");
        assert!(
            report.weight > 0.5,
            "seed {seed}: pose-mode FootPlacement should plant on floor, weight={}",
            report.weight
        );
    }
}
