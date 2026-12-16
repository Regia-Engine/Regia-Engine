// SPDX-License-Identifier: MPL-2.0
//! Observational crowd micro and change-tick regressions (ADR-10796).

use regia_animation::{components::spawn_skeleton, prelude::*, skeleton::LocalBind};
use regia_app::prelude::*;
use regia_ecs::ecs::schedule::{Schedules, SingleThreadedExecutor};
use regia_scene::Transform;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

fn crowd(count: usize, joints: usize) -> (App, Vec<Entity>) {
    let mut app = App::new();
    app.add_plugins((regia_app::MinimalPlugins, AnimationPlugin));
    app.insert_resource(regia_app::TimeUpdateStrategy::ManualDuration(
        Duration::from_millis(16),
    ));
    let skeleton = Arc::new(
        Skeleton::from_local_bind(
            (0..joints).map(|i| format!("joint_{i}")).collect(),
            (0..joints).map(|i| i.checked_sub(1).map(|p| p as u32)).collect(),
            vec![LocalBind::default(); joints],
        )
        .expect("valid chain"),
    );
    let mut entities = Vec::new();
    for _ in 0..count {
        let binding = spawn_skeleton(app.world_mut(), Arc::clone(&skeleton));
        entities.extend_from_slice(&binding.joints);
        let rig = app
            .world_mut()
            .spawn((
                Transform::default(),
                binding,
                Animator::single(AnimationClip::empty("idle", 10.0), true),
            ))
            .id();
        app.world_mut().spawn((
            Transform::default(),
            Socket {
                rig,
                name: "tip".into(),
                joint: format!("joint_{}", joints - 1),
                offset: Transform::default(),
            },
        ));
    }
    for _ in 0..3 {
        app.update();
    }
    (app, entities)
}

#[test]
fn equal_joint_poses_do_not_advance_change_ticks() {
    let _lock = regia_animation::hot_count::lock_for_test();
    let (mut app, joints) = crowd(2, 8);
    let before: Vec<_> = joints
        .iter()
        .map(|&e| {
            app.world()
                .entity(e)
                .get_ref::<Transform>()
                .expect("joint")
                .last_changed()
        })
        .collect();
    app.update();
    for (&e, tick) in joints.iter().zip(before) {
        assert_eq!(
            app.world()
                .entity(e)
                .get_ref::<Transform>()
                .expect("joint")
                .last_changed(),
            tick
        );
    }
}

#[test]
#[ignore = "observational micro; run explicitly with --ignored --nocapture"]
fn core_perf_micro() {
    let _lock = regia_animation::hot_count::lock_for_test();
    let (mut app, joints) = crowd(128, 32);
    let before = regia_animation::hot_count::joint_index_calls();
    let tick = app
        .world()
        .entity(joints[0])
        .get_ref::<Transform>()
        .expect("joint")
        .last_changed();
    let start = Instant::now();
    for _ in 0..120 {
        app.update();
    }
    let elapsed = start.elapsed().as_secs_f64() * 1e6 / 120.0;
    let changed = app
        .world()
        .entity(joints[0])
        .get_ref::<Transform>()
        .expect("joint")
        .last_changed()
        != tick;
    let mut weights = app.world_mut().query::<&MorphWeights>();
    let morph_components = weights.iter(app.world()).count();
    println!(
        "core_perf rigs=128 joints=4096 frames=120 us/frame={elapsed:.3} joint_changed={changed} morph_components={morph_components} joint_lookups={}",
        regia_animation::hot_count::joint_index_calls() - before
    );
}

#[derive(Resource, Default)]
struct MorphInsertions(usize);
fn count_morph_inserts(_: On<Insert<MorphWeights>>, mut count: ResMut<MorphInsertions>) {
    count.0 += 1;
}

#[test]
fn morphless_rigs_keep_membership_without_reinserting_weights() {
    let _lock = regia_animation::hot_count::lock_for_test();
    let (mut app, _) = crowd(2, 8);
    let mut rigs = app.world_mut().query_filtered::<Entity, With<Animator>>();
    let entities: Vec<_> = rigs.iter(app.world()).collect();
    for &rig in &entities {
        assert!(
            app.world()
                .get::<MorphWeights>(rig)
                .expect("initial output preserved")
                .0
                .is_empty()
        );
    }
    app.init_resource::<MorphInsertions>();
    app.world_mut().add_observer(count_morph_inserts);
    for _ in 0..5 {
        app.update();
    }
    assert_eq!(
        app.world().resource::<MorphInsertions>().0,
        0,
        "warm empty output must not reinsert"
    );
    let rig = entities[0];
    app.world_mut().entity_mut(rig).insert(MorphWeights(vec![0.5; 4]));
    let allocation = app.world().get::<MorphWeights>(rig).expect("weights").0.as_ptr();
    app.update();
    let weights = app
        .world()
        .get::<MorphWeights>(rig)
        .expect("existing weights remain");
    assert!(weights.0.is_empty(), "previous morph output clears");
    assert_eq!(weights.0.as_ptr(), allocation, "clearing retains the buffer");
    assert_eq!(
        app.world().resource::<MorphInsertions>().0,
        1,
        "only the explicit test insertion fires"
    );
}

#[test]
fn sockets_reuse_indices_and_forget_renamed_and_removed_targets() {
    let _lock = regia_animation::hot_count::lock_for_test();
    let (mut app, _) = crowd(2, 8);
    let before = regia_animation::hot_count::joint_index_calls();
    for _ in 0..5 {
        app.update();
    }
    assert_eq!(regia_animation::hot_count::joint_index_calls(), before);
    let mut q = app.world_mut().query_filtered::<Entity, With<Socket>>();
    let socket = q.iter(app.world()).next().expect("socket");
    let rig = app.world().get::<Socket>(socket).expect("socket").rig;
    app.world_mut().get_mut::<Socket>(socket).expect("socket").name = "renamed".into();
    app.update();
    assert!(
        !app.world()
            .resource::<SocketTargets>()
            .0
            .contains_key(&(rig, "tip".into()))
    );
    assert!(
        app.world()
            .resource::<SocketTargets>()
            .0
            .contains_key(&(rig, "renamed".into()))
    );
    app.world_mut().get_mut::<Socket>(socket).expect("socket").joint = "missing".into();
    app.update();
    let missing = regia_animation::hot_count::joint_index_calls();
    app.update();
    assert_eq!(
        regia_animation::hot_count::joint_index_calls(),
        missing,
        "missing joint is cached"
    );
    assert!(
        !app.world()
            .resource::<SocketTargets>()
            .0
            .contains_key(&(rig, "renamed".into()))
    );
    app.world_mut().get_mut::<Socket>(socket).expect("socket").joint = "joint_7".into();
    app.update();
    assert!(
        app.world()
            .resource::<SocketTargets>()
            .0
            .contains_key(&(rig, "renamed".into()))
    );
    app.world_mut().despawn(socket);
    app.update();
    assert!(
        !app.world()
            .resource::<SocketTargets>()
            .0
            .contains_key(&(rig, "renamed".into()))
    );
}

#[derive(Resource, Default)]
struct Notifications(Vec<Entity>);
fn capture(mut reader: MessageReader<AnimNotify>, mut seen: ResMut<Notifications>) {
    seen.0.extend(reader.read().map(|n| n.entity));
}

#[test]
fn parallel_rigs_publish_notifies_in_query_order() {
    let _lock = regia_animation::hot_count::lock_for_test();
    let (mut app, _) = crowd(32, 4);
    let mut all = app.world_mut().query_filtered::<Entity, With<Animator>>();
    let rigs: Vec<_> = all.iter(app.world()).collect();
    for &rig in rigs.iter().step_by(2) {
        app.world_mut().entity_mut(rig).insert(AnimVisible);
    }
    let mut q = app
        .world_mut()
        .query_filtered::<Entity, (With<Animator>, With<SkinnedMesh>, With<Transform>)>();
    let expected: Vec<_> = q.iter(app.world()).collect();
    for &rig in &expected {
        let mut clip = AnimationClip::empty("notify", 10.0);
        clip.notifies.push(Notify {
            time: 0.001,
            name: "pulse".into(),
            payload: None,
            duration: None,
        });
        *app.world_mut().get_mut::<Animator>(rig).expect("animator") = Animator::single(clip, true);
    }
    app.init_resource::<Notifications>();
    app.add_systems(
        Update,
        capture.after(regia_animation::systems::evaluate_animators),
    );
    app.update();
    assert_eq!(app.world().resource::<Notifications>().0, expected);
    app.update();
    assert_eq!(
        app.world().resource::<Notifications>().0,
        expected,
        "staged messages drain once"
    );
}

#[test]
fn socket_cache_does_not_retain_the_skeleton_and_observes_in_place_edits() {
    let _lock = regia_animation::hot_count::lock_for_test();
    let (mut app, _) = crowd(1, 8);
    let mut q = app.world_mut().query_filtered::<Entity, With<SkinnedMesh>>();
    let rig = q.iter(app.world()).next().expect("rig");
    let before = regia_animation::hot_count::joint_index_calls();
    {
        let mut binding = app.world_mut().get_mut::<SkinnedMesh>(rig).expect("rig");
        let skeleton = Arc::get_mut(&mut binding.skeleton).expect("socket cache must not retain the asset");
        skeleton.joint_names.swap(0, 7);
    }
    app.update();
    assert_eq!(regia_animation::hot_count::joint_index_calls(), before + 1);
    app.update();
    assert_eq!(regia_animation::hot_count::joint_index_calls(), before + 1);
}

/// Morph-weight inserts and socket joint-name lookups of 120 warm crowd frames (128 rigs, 32 joints,
/// one socket each) on the single-threaded executor: the `perf-count` lines of the
/// `morph_weight_inserts` and `socket_joint_lookups` rows in `docs/perf/budgets.ron` (ADR-10860).
/// Both counts are 0 per frame with the caches; the pre-cache code inserted an empty
/// `MorphWeights` and looked a socket's joint up by name on every rig every frame.
#[test]
#[ignore = "perf-budgets count; run with --ignored --nocapture perf_count"]
fn perf_count_crowd_morph_inserts_and_socket_lookups() {
    const FRAMES: usize = 120;
    let _lock = regia_animation::hot_count::lock_for_test();
    let measure = || {
        let (mut app, _) = crowd(128, 32);
        let mut schedules = app.world_mut().resource_mut::<Schedules>();
        for (_, schedule) in schedules.iter_mut() {
            schedule.set_executor(SingleThreadedExecutor::new());
        }
        app.init_resource::<MorphInsertions>();
        app.world_mut().add_observer(count_morph_inserts);
        let lookups = regia_animation::hot_count::joint_index_calls();
        for _ in 0..FRAMES {
            app.update();
        }
        (
            app.world().resource::<MorphInsertions>().0,
            regia_animation::hot_count::joint_index_calls() - lookups,
        )
    };
    let (inserts, lookups) = measure();
    assert_eq!((inserts, lookups), measure(), "the counts repeat");
    println!("perf-count morph_weight_inserts: ops={FRAMES} events={inserts}");
    println!("perf-count socket_joint_lookups: ops={FRAMES} events={lookups}");
}
