// SPDX-License-Identifier: MPL-2.0
//! Isolated graph-evaluation throughput, with an output-bit checksum (ADR-10796).
use regia_animation::{
    AnimationPlugin,
    components::{Animator, spawn_skeleton},
    pose_eval::demo::{AIM, SPEED, demo_net_character},
    systems::evaluate_animators,
};
use regia_app::{App, MinimalPlugins, TimeUpdateStrategy};
use regia_ecs::prelude::*;
use regia_scene::Transform;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

fn main() {
    for count in [128, 1024] {
        bench(count);
    }
}

fn bench(count: usize) {
    let Some((skeleton, graph, clips)) = demo_net_character() else {
        eprintln!("demo skeleton unavailable");
        return;
    };
    let skeleton = Arc::new(skeleton);
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, AnimationPlugin));
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(16)));
    for _ in 0..count {
        let binding = spawn_skeleton(app.world_mut(), Arc::clone(&skeleton));
        let mut animator = Animator::graph(graph.clone(), clips.clone());
        animator.set(SPEED, 2.0);
        animator.set(AIM, 1.0);
        app.world_mut().spawn((Transform::default(), binding, animator));
    }
    for _ in 0..3 {
        app.update();
    }
    let mut schedule = Schedule::default();
    schedule.add_systems(evaluate_animators);
    for _ in 0..3 {
        schedule.run(app.world_mut());
    }
    let start = Instant::now();
    for _ in 0..120 {
        schedule.run(app.world_mut());
    }
    let us = start.elapsed().as_secs_f64() * 1e6 / 120.0;
    let mut checksum = 0xcbf2_9ce4_8422_2325u64;
    let mut rigs = app.world_mut().query::<&Animator>();
    for animator in rigs.iter(app.world()) {
        for rotation in &animator.evaluated_pose().rotations {
            for value in rotation.to_array() {
                checksum = checksum.wrapping_mul(0x100_0000_01b3) ^ u64::from(value.to_bits());
            }
        }
    }
    println!(
        "core_perf graph_evaluation rigs={count} joints={} frames=120 us/frame={us:.3} checksum={checksum}",
        skeleton.len()
    );
}
